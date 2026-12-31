import { Loader2, Plus, RotateCw } from "lucide-react";
import { useCallback, useEffect, useId, useMemo, useState, type FormEvent } from "react";

import { cn } from "../../lib/cn";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { Label } from "../ui/label";
import {
  cronClient as defaultCronClient,
  type CronClient,
  type CronJob,
  type CronPreset,
  type CronRun,
} from "./cronClient";
import { CronJobRow, type CronJobBusyAction } from "./CronJobRow";
import { CronPresetGallery } from "./CronPresetGallery";
import { CronRunHistory } from "./CronRunHistory";

const SECTION_HEADING =
  "flex items-center justify-between px-0.5 text-xs font-medium uppercase tracking-wide text-muted-foreground";

export interface AutomationsPanelProps {
  readonly client?: CronClient;
  readonly className?: string;
}

function upsertJob(list: readonly CronJob[], next: CronJob): CronJob[] {
  const index = list.findIndex((item) => item.id === next.id);
  if (index === -1) return [next, ...list];
  const copy = [...list];
  copy[index] = next;
  return copy;
}

export function AutomationsPanel({ client = defaultCronClient, className }: AutomationsPanelProps) {
  const [presets, setPresets] = useState<CronPreset[]>([]);
  const [jobs, setJobs] = useState<CronJob[]>([]);
  const [runs, setRuns] = useState<CronRun[]>([]);
  const [selectedJobId, setSelectedJobId] = useState<string | null>(null);

  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<PlainError | null>(null);

  const [runsLoading, setRunsLoading] = useState(false);
  const [runsError, setRunsError] = useState<PlainError | null>(null);

  const [installingId, setInstallingId] = useState<string | null>(null);
  const [presetErrors, setPresetErrors] = useState<Record<string, PlainError>>({});
  const [presetNotices, setPresetNotices] = useState<Record<string, string>>({});

  const [busyJobAction, setBusyJobAction] = useState<Record<string, CronJobBusyAction>>({});
  const [jobErrors, setJobErrors] = useState<Record<string, PlainError>>({});
  const [jobNotices, setJobNotices] = useState<Record<string, string>>({});

  // Custom job creation form state
  const [scheduleInput, setScheduleInput] = useState("0 9 * * 1-5");
  const [promptInput, setPromptInput] = useState("");
  const [jobIdInput, setJobIdInput] = useState("");
  const [sessionKeyInput, setSessionKeyInput] = useState("");
  const [creating, setCreating] = useState(false);
  const [createError, setCreateError] = useState<PlainError | string | null>(null);
  const [createNotice, setCreateNotice] = useState<string | null>(null);

  const scheduleFieldId = useId();
  const promptFieldId = useId();
  const jobIdFieldId = useId();
  const sessionKeyFieldId = useId();

  const loadRuns = useCallback(
    async (jobId: string | null) => {
      setRunsLoading(true);
      setRunsError(null);
      try {
        const fetched = await client.listRuns(jobId ? { jobId, limit: 50 } : { limit: 50 });
        setRuns(fetched);
      } catch (error) {
        setRunsError(plainError(error, tr("Couldn't load run history.", "실행 기록을 불러오지 못했습니다.")));
      } finally {
        setRunsLoading(false);
      }
    },
    [client],
  );

  const loadAll = useCallback(async () => {
    setLoading(true);
    setLoadError(null);
    try {
      const [fetchedPresets, fetchedJobs, fetchedRuns] = await Promise.all([
        client.listPresets(),
        client.listJobs(),
        client.listRuns(selectedJobId ? { jobId: selectedJobId, limit: 50 } : { limit: 50 }),
      ]);
      setPresets(fetchedPresets);
      setJobs(fetchedJobs);
      setRuns(fetchedRuns);
    } catch (error) {
      setLoadError(plainError(error, tr("Couldn't load automations.", "자동화 목록을 불러오지 못했습니다.")));
    } finally {
      setLoading(false);
    }
  }, [client, selectedJobId]);

  useEffect(() => {
    void loadAll();
  }, [loadAll]);

  const installedPresetIds = useMemo(() => {
    const ids = new Set<string>();
    for (const job of jobs) {
      const presetId = job.payload?.preset_id;
      if (typeof presetId === "string" && presetId.trim()) {
        ids.add(presetId.trim());
      } else if (job.id.startsWith("preset:")) {
        const stripped = job.id.slice("preset:".length).split(":")[0];
        if (stripped) ids.add(stripped);
      }
    }
    return ids;
  }, [jobs]);

  const selectedJob = useMemo(
    () => (selectedJobId ? jobs.find((item) => item.id === selectedJobId) ?? null : null),
    [jobs, selectedJobId],
  );

  const selectedJobLabel = useMemo(() => {
    if (!selectedJob) return undefined;
    return typeof selectedJob.payload?.preset_name === "string" && selectedJob.payload.preset_name.trim()
      ? selectedJob.payload.preset_name
      : selectedJob.id;
  }, [selectedJob]);

  const handleSelectJob = (jobId: string) => {
    const nextId = selectedJobId === jobId ? null : jobId;
    setSelectedJobId(nextId);
    void loadRuns(nextId);
  };

  const handleInstallPreset = async (preset: CronPreset) => {
    setInstallingId(preset.id);
    setPresetErrors((prev) => {
      const next = { ...prev };
      delete next[preset.id];
      return next;
    });
    setPresetNotices((prev) => {
      const next = { ...prev };
      delete next[preset.id];
      return next;
    });

    try {
      const result = await client.installPreset(preset.id, { dedupe: true });
      setJobs((prev) => upsertJob(prev, result.job));
      setPresetNotices((prev) => ({
        ...prev,
        [preset.id]: result.deduped ? "Already installed (deduped)" : "Installed",
      }));
    } catch (error) {
      setPresetErrors((prev) => ({
        ...prev,
        [preset.id]: plainError(error, tr("Couldn't install this preset.", "이 프리셋을 설치하지 못했습니다.")),
      }));
    } finally {
      setInstallingId((current) => (current === preset.id ? null : current));
    }
  };

  const handleCreateJob = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setCreateError(null);
    setCreateNotice(null);

    const expression = scheduleInput.trim();
    const prompt = promptInput.trim();
    if (!expression) {
      setCreateError(tr("Schedule expression is required.", "일정 표현식을 입력해 주세요."));
      return;
    }
    if (!prompt) {
      setCreateError(tr("Prompt is required.", "프롬프트를 입력해 주세요."));
      return;
    }

    setCreating(true);
    try {
      const created = await client.createJob({
        id: jobIdInput.trim() || undefined,
        expression,
        session_key: sessionKeyInput.trim() || undefined,
        payload: {
          prompt,
          one_shot: expression.startsWith("once:"),
        },
        enabled: true,
      });
      setJobs((prev) => upsertJob(prev, created));
      setPromptInput("");
      setJobIdInput("");
      setSessionKeyInput("");
      setCreateNotice(`Scheduled ${created.id}`);
    } catch (error) {
      setCreateError(plainError(error, tr("Couldn't create this job.", "이 작업을 만들지 못했습니다.")));
    } finally {
      setCreating(false);
    }
  };

  const setJobBusy = (jobId: string, action: CronJobBusyAction) => {
    setBusyJobAction((prev) => ({ ...prev, [jobId]: action }));
  };

  const clearJobMessages = (jobId: string) => {
    setJobErrors((prev) => {
      const next = { ...prev };
      delete next[jobId];
      return next;
    });
    setJobNotices((prev) => {
      const next = { ...prev };
      delete next[jobId];
      return next;
    });
  };

  const handlePauseJob = async (jobId: string) => {
    clearJobMessages(jobId);
    setJobBusy(jobId, "pause");
    try {
      const updated = await client.pauseJob(jobId);
      setJobs((prev) => upsertJob(prev, updated));
      setJobNotices((prev) => ({ ...prev, [jobId]: "Paused" }));
    } catch (error) {
      setJobErrors((prev) => ({
        ...prev,
        [jobId]: plainError(error, tr("Couldn't pause this job.", "이 작업을 일시정지하지 못했습니다.")),
      }));
    } finally {
      setJobBusy(jobId, null);
    }
  };

  const handleResumeJob = async (jobId: string) => {
    clearJobMessages(jobId);
    setJobBusy(jobId, "resume");
    try {
      const updated = await client.resumeJob(jobId);
      setJobs((prev) => upsertJob(prev, updated));
      setJobNotices((prev) => ({ ...prev, [jobId]: "Resumed" }));
    } catch (error) {
      setJobErrors((prev) => ({
        ...prev,
        [jobId]: plainError(error, tr("Couldn't resume this job.", "이 작업을 다시 시작하지 못했습니다.")),
      }));
    } finally {
      setJobBusy(jobId, null);
    }
  };

  const handleTriggerJob = async (jobId: string) => {
    clearJobMessages(jobId);
    setJobBusy(jobId, "trigger");
    try {
      const triggered = await client.triggerJob(jobId);
      setJobs((prev) =>
        prev.map((item) =>
          item.id === jobId ? { ...item, next_run_at: triggered.next_run_at } : item,
        ),
      );
      setJobNotices((prev) => ({ ...prev, [jobId]: "Triggered" }));
      void loadRuns(selectedJobId ?? jobId);
    } catch (error) {
      setJobErrors((prev) => ({
        ...prev,
        [jobId]: plainError(error, tr("Couldn't run this job.", "이 작업을 실행하지 못했습니다.")),
      }));
    } finally {
      setJobBusy(jobId, null);
    }
  };

  const handleDeleteJob = async (jobId: string) => {
    clearJobMessages(jobId);
    setJobBusy(jobId, "delete");
    try {
      await client.deleteJob(jobId);
      setJobs((prev) => prev.filter((item) => item.id !== jobId));
      if (selectedJobId === jobId) {
        setSelectedJobId(null);
        void loadRuns(null);
      }
    } catch (error) {
      setJobErrors((prev) => ({
        ...prev,
        [jobId]: plainError(error, tr("Couldn't delete this job.", "이 작업을 삭제하지 못했습니다.")),
      }));
    } finally {
      setJobBusy(jobId, null);
    }
  };

  return (
    <div
      data-testid="automations-panel"
      className={cn("flex flex-col gap-6 bg-background text-foreground", className)}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h2 className="text-sm font-semibold text-foreground">Automations</h2>
          <p className="text-xs text-muted-foreground">
            Install built-in coding-agent cron presets or schedule custom 5-field cron and one-shot jobs.
          </p>
        </div>
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={loading}
          aria-label="Refresh automations"
          onClick={() => void loadAll()}
          className="h-7 px-2.5 text-[11px]"
        >
          <RotateCw
            aria-hidden
            className={cn("size-3.5", loading && "animate-spin motion-reduce:animate-none")}
          />
          Refresh
        </Button>
      </div>

      {loadError ? (
        <ErrorNote
          error={loadError}
          className="rounded-xl border border-destructive/50 bg-card px-3.5 py-2.5"
        />
      ) : null}

      {loading && presets.length === 0 && jobs.length === 0 ? (
        <div role="status" className="flex items-center gap-2 py-6 text-xs text-muted-foreground">
          <Loader2 aria-hidden className="size-4 animate-spin motion-reduce:animate-none" />
          Loading automations…
        </div>
      ) : (
        <>
          <section aria-label="Built-in presets" className="flex flex-col gap-2.5">
            <div className={SECTION_HEADING}>
              <span>Built-in presets</span>
              <span className="tabular-nums">{presets.length}</span>
            </div>
            <CronPresetGallery
              presets={presets}
              installedPresetIds={installedPresetIds}
              installingId={installingId}
              errorByPresetId={presetErrors}
              noticeByPresetId={presetNotices}
              onInstall={(preset) => void handleInstallPreset(preset)}
            />
          </section>

          <section aria-label="Create custom automation" className="flex flex-col gap-2.5">
            <div className={SECTION_HEADING}>
              <span>Create custom job</span>
              <span>5-field cron or once:</span>
            </div>
            <form
              onSubmit={(event) => void handleCreateJob(event)}
              data-testid="cron-create-form"
              className="flex flex-col gap-3 rounded-xl border border-border bg-card p-3.5"
            >
              <div className="grid gap-3 sm:grid-cols-2">
                <div className="flex flex-col gap-1.5">
                  <Label htmlFor={scheduleFieldId} className="text-xs font-medium text-foreground">
                    Schedule
                  </Label>
                  <Input
                    id={scheduleFieldId}
                    value={scheduleInput}
                    onChange={(event) => setScheduleInput(event.target.value)}
                    placeholder="0 9 * * 1-5 or once:2026-12-20T09:00:00Z"
                    className="h-8 font-mono text-xs"
                  />
                  <span className="text-[11px] text-muted-foreground">
                    Use 5-field cron (min hr dom mon dow) or <code className="font-mono">once:&lt;RFC3339&gt;</code>.
                  </span>
                </div>

                <div className="grid gap-3 sm:grid-cols-2">
                  <div className="flex flex-col gap-1.5">
                    <Label htmlFor={jobIdFieldId} className="text-xs font-medium text-foreground">
                      Job ID (optional)
                    </Label>
                    <Input
                      id={jobIdFieldId}
                      value={jobIdInput}
                      onChange={(event) => setJobIdInput(event.target.value)}
                      placeholder="nightly-lint"
                      className="h-8 font-mono text-xs"
                    />
                  </div>
                  <div className="flex flex-col gap-1.5">
                    <Label htmlFor={sessionKeyFieldId} className="text-xs font-medium text-foreground">
                      Session key (optional)
                    </Label>
                    <Input
                      id={sessionKeyFieldId}
                      value={sessionKeyInput}
                      onChange={(event) => setSessionKeyInput(event.target.value)}
                      placeholder="repo-main"
                      className="h-8 font-mono text-xs"
                    />
                  </div>
                </div>
              </div>

              <div className="flex flex-col gap-1.5">
                <Label htmlFor={promptFieldId} className="text-xs font-medium text-foreground">
                  Prompt
                </Label>
                <Input
                  id={promptFieldId}
                  value={promptInput}
                  onChange={(event) => setPromptInput(event.target.value)}
                  placeholder="Inspect open pull requests and summarize blockers"
                  className="h-8 text-xs"
                />
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-1.5">
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    onClick={() => setScheduleInput("0 9 * * 1-5")}
                    className="h-6 px-2 font-mono text-[11px] text-muted-foreground"
                  >
                    Weekdays 9:00
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    onClick={() => setScheduleInput("once:2026-12-20T09:00:00Z")}
                    className="h-6 px-2 font-mono text-[11px] text-muted-foreground"
                  >
                    One-shot
                  </Button>
                </div>

                <Button
                  type="submit"
                  size="sm"
                  disabled={creating}
                  className="h-7 px-3 text-[11px]"
                >
                  {creating ? (
                    <Loader2 aria-hidden className="size-3 animate-spin motion-reduce:animate-none" />
                  ) : (
                    <Plus aria-hidden className="size-3" />
                  )}
                  {creating ? "Creating…" : "Create job"}
                </Button>
              </div>

              {createNotice ? (
                <p role="status" className="text-xs text-status-success">
                  {createNotice}
                </p>
              ) : null}

              {createError ? <ErrorNote error={createError} /> : null}
            </form>
          </section>

          <section aria-label="Scheduled jobs" className="flex flex-col gap-2.5">
            <div className={SECTION_HEADING}>
              <span>Scheduled jobs</span>
              <span className="tabular-nums">{jobs.length}</span>
            </div>

            {jobs.length === 0 ? (
              <div className="rounded-xl border border-border bg-card px-4 py-6 text-center text-xs text-muted-foreground">
                No scheduled jobs yet. Install a preset above or create a custom automation.
              </div>
            ) : (
              <div className="flex flex-col gap-2">
                {jobs.map((job) => (
                  <CronJobRow
                    key={job.id}
                    job={job}
                    selected={selectedJobId === job.id}
                    busyAction={busyJobAction[job.id] ?? null}
                    error={jobErrors[job.id] ?? null}
                    notice={jobNotices[job.id] ?? null}
                    onSelect={handleSelectJob}
                    onPause={(id) => void handlePauseJob(id)}
                    onResume={(id) => void handleResumeJob(id)}
                    onTrigger={(id) => void handleTriggerJob(id)}
                    onDelete={(id) => void handleDeleteJob(id)}
                  />
                ))}
              </div>
            )}
          </section>

          <CronRunHistory
            jobId={selectedJobId}
            jobLabel={selectedJobLabel}
            runs={runs}
            loading={runsLoading}
            error={runsError}
            onRefresh={() => void loadRuns(selectedJobId)}
          />
        </>
      )}
    </div>
  );
}
