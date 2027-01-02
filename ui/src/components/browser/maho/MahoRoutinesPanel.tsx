// Maho Routines sidebar panel: scheduled browser tasks bridged to Hub cron
// (`cmd_hub_cron`) with a clean local fallback when the Hub is parked.

import {
  AlertCircle,
  Clock,
  LoaderCircle,
  Pause,
  Play,
  Plus,
  Trash2,
  X,
} from "lucide-react";
import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";

import {
  createBrowserRoutine,
  deleteBrowserRoutine,
  extractParityError,
  listBrowserRoutines,
  toggleBrowserRoutine,
  type BrowserRoutine,
} from "../../../lib/browserParityIpc";

export type RoutineSchedulePreset = "daily-9am" | "hourly" | "weekdays-9am" | "custom";

export const ROUTINE_SCHEDULE_PRESETS: ReadonlyArray<{
  id: RoutineSchedulePreset;
  label: string;
  expression: string;
}> = [
  { id: "daily-9am", label: "Daily 9am", expression: "0 9 * * *" },
  { id: "hourly", label: "Hourly", expression: "0 * * * *" },
  { id: "weekdays-9am", label: "Weekdays 9am", expression: "0 9 * * 1-5" },
  { id: "custom", label: "Custom cron", expression: "" },
];

export function formatRoutineSchedule(expression: string): string {
  const trimmed = expression.trim();
  const preset = ROUTINE_SCHEDULE_PRESETS.find((item) => item.expression && item.expression === trimmed);
  return preset ? `${preset.label} (${trimmed})` : trimmed;
}

function statusBadgeLabel(status: BrowserRoutine["lastRunStatus"]): string {
  switch (status) {
    case "running":
      return "Running";
    case "succeeded":
      return "Succeeded";
    case "failed":
      return "Failed";
    case "idle":
    default:
      return "Idle";
  }
}

export type MahoRoutinesPanelProps = {
  profileId?: string;
  /** Sends the routine prompt to `MahoBrowserChatPanel` immediately. */
  onRunRoutine?: (routine: BrowserRoutine) => void;
  onClose?: () => void;
  listRoutines?: typeof listBrowserRoutines;
  createRoutine?: typeof createBrowserRoutine;
  toggleRoutine?: typeof toggleBrowserRoutine;
  deleteRoutine?: typeof deleteBrowserRoutine;
};

export function MahoRoutinesPanel({
  profileId = "default",
  onRunRoutine,
  onClose,
  listRoutines = listBrowserRoutines,
  createRoutine = createBrowserRoutine,
  toggleRoutine = toggleBrowserRoutine,
  deleteRoutine = deleteBrowserRoutine,
}: MahoRoutinesPanelProps) {
  const [routines, setRoutines] = useState<BrowserRoutine[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busyIds, setBusyIds] = useState<Set<string>>(() => new Set());
  const reqIdRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      reqIdRef.current += 1;
    };
  }, []);

  const [creating, setCreating] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [nameDraft, setNameDraft] = useState("");
  const [preset, setPreset] = useState<RoutineSchedulePreset>("daily-9am");
  const [customCron, setCustomCron] = useState("*/30 * * * *");
  const [promptDraft, setPromptDraft] = useState("");

  const load = useCallback(async () => {
    const reqId = ++reqIdRef.current;
    setLoading(true);
    setError(null);
    try {
      const items = await listRoutines();
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setRoutines(items);
    } catch (err) {
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setError(extractParityError(err, "Could not load browser routines.").message);
    } finally {
      if (mountedRef.current && reqId === reqIdRef.current) {
        setLoading(false);
      }
    }
  }, [listRoutines]);

  useEffect(() => {
    void load();
  }, [load]);

  const resolvedSchedule =
    preset === "custom"
      ? customCron.trim()
      : (ROUTINE_SCHEDULE_PRESETS.find((item) => item.id === preset)?.expression ?? "0 9 * * *");

  const canSubmit = Boolean(nameDraft.trim() && resolvedSchedule && promptDraft.trim() && !submitting);

  const handleCreate = async (event: FormEvent) => {
    event.preventDefault();
    if (!canSubmit) return;
    reqIdRef.current += 1;
    setSubmitting(true);
    setError(null);
    try {
      const created = await createRoutine({
        name: nameDraft.trim(),
        schedule: resolvedSchedule,
        prompt: promptDraft.trim(),
        profileId,
      });
      if (!mountedRef.current) return;
      setRoutines((current) => [created, ...current.filter((item) => item.id !== created.id)]);
      setNameDraft("");
      setPromptDraft("");
      setPreset("daily-9am");
      setCreating(false);
    } catch (err) {
      if (!mountedRef.current) return;
      setError(extractParityError(err, "Could not create routine.").message);
    } finally {
      if (mountedRef.current) setSubmitting(false);
    }
  };

  const handleTogglePaused = async (routine: BrowserRoutine) => {
    reqIdRef.current += 1;
    setBusyIds((prev) => new Set(prev).add(routine.id));
    setError(null);
    try {
      const updated = await toggleRoutine(routine.id, !routine.paused);
      if (!mountedRef.current) return;
      setRoutines((current) => current.map((item) => (item.id === updated.id ? updated : item)));
    } catch (err) {
      if (!mountedRef.current) return;
      setError(extractParityError(err, "Could not update routine state.").message);
    } finally {
      if (mountedRef.current) {
        setBusyIds((prev) => {
          const next = new Set(prev);
          next.delete(routine.id);
          return next;
        });
      }
    }
  };

  const handleDelete = async (routine: BrowserRoutine) => {
    reqIdRef.current += 1;
    setBusyIds((prev) => new Set(prev).add(routine.id));
    setError(null);
    try {
      await deleteRoutine(routine.id);
      if (!mountedRef.current) return;
      setRoutines((current) => current.filter((item) => item.id !== routine.id));
    } catch (err) {
      if (!mountedRef.current) return;
      setError(extractParityError(err, "Could not delete routine.").message);
    } finally {
      if (mountedRef.current) {
        setBusyIds((prev) => {
          const next = new Set(prev);
          next.delete(routine.id);
          return next;
        });
      }
    }
  };

  const activeCount = routines.filter((item) => !item.paused).length;

  return (
    <section
      aria-label="Browser routines"
      data-testid="maho-routines-panel"
      className="flex h-full min-h-0 flex-col gap-2 px-2 py-2 text-foreground"
    >
      <header className="flex items-center justify-between gap-1.5">
        <div className="flex min-w-0 items-center gap-1.5">
          <Clock className="size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
          <h2 className="truncate text-xs font-semibold">Routines</h2>
          <span
            data-testid="maho-routines-count"
            className="rounded-full bg-[var(--surface-hover)] px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground"
          >
            {activeCount}
          </span>
        </div>
        <div className="flex items-center gap-1">
          <button
            type="button"
            aria-expanded={creating}
            aria-label={creating ? "Cancel new routine" : "New routine"}
            data-testid="maho-routines-new-toggle"
            onClick={() => setCreating((open) => !open)}
            className="inline-flex h-6 items-center gap-1 rounded-md border border-border/60 bg-[var(--surface-hover)] px-2 text-[11px] font-medium transition-colors hover:opacity-90"
          >
            <Plus className="size-3" aria-hidden="true" />
            <span>New</span>
          </button>
          {onClose ? (
            <button
              type="button"
              aria-label="Close routines"
              onClick={onClose}
              className="inline-flex size-6 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-[var(--surface-hover)] hover:text-foreground"
            >
              <X className="size-3.5" aria-hidden="true" />
            </button>
          ) : null}
        </div>
      </header>

      {error ? (
        <div
          role="alert"
          data-testid="maho-routines-error"
          className="flex items-start gap-1.5 rounded-md border border-destructive/40 bg-destructive/10 px-2 py-1.5 text-[11px] text-destructive"
        >
          <AlertCircle className="mt-0.5 size-3 shrink-0" aria-hidden="true" />
          <span className="min-w-0 flex-1">{error}</span>
        </div>
      ) : null}

      {creating ? (
        <form
          onSubmit={(event) => void handleCreate(event)}
          data-testid="maho-routines-create-form"
          className="flex flex-col gap-2 rounded-lg border border-border/60 bg-card p-2"
        >
          <label className="flex flex-col gap-1">
            <span className="text-[10px] font-medium text-muted-foreground">
              Name
            </span>
            <input
              type="text"
              aria-label="Routine name"
              placeholder="Morning PR triage"
              value={nameDraft}
              onChange={(event) => setNameDraft(event.target.value)}
              className="h-7 rounded-md border border-border bg-background px-2 text-xs text-foreground outline-none focus:ring-1 focus:ring-ring"
            />
          </label>

          <label className="flex flex-col gap-1">
            <span className="text-[10px] font-medium text-muted-foreground">
              Schedule
            </span>
            <select
              aria-label="Routine schedule preset"
              value={preset}
              onChange={(event) => setPreset(event.target.value as RoutineSchedulePreset)}
              className="h-7 rounded-md border border-border bg-background px-2 text-xs text-foreground outline-none focus:ring-1 focus:ring-ring"
            >
              {ROUTINE_SCHEDULE_PRESETS.map((item) => (
                <option key={item.id} value={item.id}>
                  {item.label}
                </option>
              ))}
            </select>
          </label>

          {preset === "custom" ? (
            <label className="flex flex-col gap-1">
              <span className="text-[10px] font-medium text-muted-foreground">
                Cron expression
              </span>
              <input
                type="text"
                aria-label="Custom cron expression"
                placeholder="*/30 * * * *"
                value={customCron}
                onChange={(event) => setCustomCron(event.target.value)}
                className="h-7 rounded-md border border-border bg-background px-2 font-mono text-[11px] text-foreground outline-none focus:ring-1 focus:ring-ring"
              />
            </label>
          ) : null}

          <label className="flex flex-col gap-1">
            <span className="text-[10px] font-medium text-muted-foreground">
              Task prompt
            </span>
            <textarea
              rows={3}
              aria-label="Routine prompt"
              placeholder="Check open pull requests and summarize blockers."
              value={promptDraft}
              onChange={(event) => setPromptDraft(event.target.value)}
              className="resize-none rounded-md border border-border bg-background px-2 py-1.5 text-xs text-foreground outline-none focus:ring-1 focus:ring-ring"
            />
          </label>

          <div className="flex items-center justify-end gap-1.5">
            <button
              type="button"
              onClick={() => setCreating(false)}
              className="h-6 rounded-md px-2 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              Cancel
            </button>
            <button
              type="submit"
              disabled={!canSubmit}
              data-testid="maho-routines-create-submit"
              className="inline-flex h-6 items-center gap-1 rounded-md bg-primary px-2.5 text-[11px] font-medium text-primary-foreground transition-opacity disabled:opacity-40"
            >
              {submitting ? <LoaderCircle className="size-3 animate-spin" aria-hidden="true" /> : null}
              <span>Create routine</span>
            </button>
          </div>
        </form>
      ) : null}

      <div className="flex min-h-0 flex-1 flex-col gap-1.5 overflow-y-auto">
        {loading ? (
          <div className="flex items-center justify-center gap-2 py-6 text-[11px] text-muted-foreground">
            <LoaderCircle className="size-3.5 animate-spin" aria-hidden="true" />
            <span>Loading routines…</span>
          </div>
        ) : routines.length === 0 ? (
          <div
            data-testid="maho-routines-empty"
            className="flex flex-col items-center gap-1.5 rounded-lg border border-dashed border-border/60 px-3 py-5 text-center"
          >
            <Clock className="size-4 text-muted-foreground" aria-hidden="true" />
            <p className="text-xs font-medium">No browser routines yet</p>
            <p className="text-[11px] text-muted-foreground">
              Schedule recurring browser tasks or trigger them on demand.
            </p>
          </div>
        ) : (
          <ul aria-label="Scheduled routines" className="flex flex-col gap-1.5">
            {routines.map((routine) => {
              const isBusy = busyIds.has(routine.id);
              return (
                <li
                  key={routine.id}
                  data-testid={`maho-routine-row-${routine.id}`}
                  data-paused={routine.paused ? "true" : "false"}
                  className="flex flex-col gap-1.5 rounded-lg border border-border/50 bg-card p-2"
                >
                  <div className="flex items-start justify-between gap-1.5">
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-1.5">
                        <span className="truncate text-xs font-medium">{routine.name}</span>
                        <span
                          data-testid={`maho-routine-state-${routine.id}`}
                          className={`shrink-0 rounded-full px-1.5 py-0.5 text-[9px] font-semibold uppercase tracking-wide ${
                            routine.paused
                              ? "bg-muted text-muted-foreground"
                              : "bg-primary/15 text-primary"
                          }`}
                        >
                          {routine.paused ? "Paused" : "Active"}
                        </span>
                      </div>
                      <div className="mt-0.5 flex flex-wrap items-center gap-1.5 text-[10px] text-muted-foreground">
                        <span className="font-mono">{formatRoutineSchedule(routine.schedule)}</span>
                        <span aria-hidden="true">·</span>
                        <span data-testid={`maho-routine-last-status-${routine.id}`}>
                          {statusBadgeLabel(routine.lastRunStatus)}
                        </span>
                        {routine.source === "local" ? (
                          <>
                            <span aria-hidden="true">·</span>
                            <span>Local</span>
                          </>
                        ) : null}
                      </div>
                    </div>
                  </div>

                  {routine.prompt ? (
                    <p className="line-clamp-2 text-[11px] text-muted-foreground">
                      {routine.prompt}
                    </p>
                  ) : null}

                  <div className="flex items-center justify-end gap-1">
                    {onRunRoutine ? (
                      <button
                        type="button"
                        aria-label={`Run ${routine.name} now`}
                        data-testid={`maho-routine-run-${routine.id}`}
                        disabled={isBusy}
                        onClick={() => onRunRoutine(routine)}
                        className="inline-flex h-6 items-center gap-1 rounded-md border border-border/60 bg-background/80 px-2 text-[10px] font-medium text-foreground transition-colors hover:bg-accent disabled:opacity-40"
                      >
                        <Play className="size-2.5" aria-hidden="true" />
                        <span>Run now</span>
                      </button>
                    ) : null}
                    <button
                      type="button"
                      aria-label={routine.paused ? `Resume ${routine.name}` : `Pause ${routine.name}`}
                      data-testid={`maho-routine-toggle-${routine.id}`}
                      disabled={isBusy}
                      onClick={() => void handleTogglePaused(routine)}
                      className="inline-flex h-6 items-center gap-1 rounded-md border border-border/60 bg-background/80 px-2 text-[10px] font-medium text-foreground transition-colors hover:bg-accent disabled:opacity-40"
                    >
                      {routine.paused ? (
                        <>
                          <Play className="size-2.5" aria-hidden="true" />
                          <span>Resume</span>
                        </>
                      ) : (
                        <>
                          <Pause className="size-2.5" aria-hidden="true" />
                          <span>Pause</span>
                        </>
                      )}
                    </button>
                    <button
                      type="button"
                      aria-label={`Delete ${routine.name}`}
                      data-testid={`maho-routine-delete-${routine.id}`}
                      disabled={isBusy}
                      onClick={() => void handleDelete(routine)}
                      className="inline-flex size-6 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-destructive/15 hover:text-destructive disabled:opacity-40"
                    >
                      <Trash2 className="size-3" aria-hidden="true" />
                    </button>
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      </div>
    </section>
  );
}
