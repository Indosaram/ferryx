// One owner command split into parts, and what bounds it: the harnesses the hub reports, the
// core choice, run limits, autonomy rules, usage limits and Stop everything / Resume. Shared by
// the desktop workspace and the phone. Every harness name comes from the hub.
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import { handleExternalLinkClick, safeExternalUrl } from "../../lib/externalLinks";
import {
  orchestrationEnvelope,
  parseOrchestration,
  type BacklogItemState,
  type DeliveryMode,
  type OrchestrationBacklog,
  type OrchestrationBacklogItem,
  type OrchestrationDelivery,
  type OrchestrationGoal,
  type OrchestrationHarness,
  type OrchestrationOp,
  type OrchestrationView,
  type RuleDecision,
  type SupervisorSurface,
  type UnifiedSupervisorClient,
} from "../../lib/unifiedSupervisor";
import type { HubMessenger } from "../../lib/supervisorModel";

export const ORCHESTRATION_COPY = {
  title: "Agents and parts",
  loading: "Loading agents…",
  unsupported: "The hub on this computer does not support parts yet. Update Ferryx on it.",
  empty: "No split commands yet. When one command is split into parts, they show here.",
  stop: "Stop everything",
  resume: "Resume",
  stopped: "Everything is stopped. Nothing starts until you resume.",
  harnesses: "Harnesses",
  noHarnesses: "The hub reports no harnesses.",
  core: "Core",
  fallback: "Fallback core",
  notChosen: "Not chosen",
  noFallback: "None",
  coreModel: "Core model",
  fallbackModel: "Fallback model",
  modelDefault: "Harness default",
  programDefault: "Found automatically",
  noCore: "No core harness is configured.",
  limits: "Run limits",
  rules: "Autonomy rules",
  usage: "Usage limits",
  messengers: "Messengers",
  noMessengers: "This hub has no messengers built in.",
  tryAgain: "Try again",
  offline: "The supervisor's computer cannot be reached right now.",
  backlog: "Backlog",
  backlogEmpty: "Nothing is waiting. To add work, tell the supervisor to do something later.",
  backlogLimit: "Backlog work at once",
  backlogPause: "Pause the backlog",
  backlogResume: "Resume the backlog",
  priority: "Priority",
  answer: "Your answer",
  send: "Send",
  cancel: "Cancel",
  cancelRunning: "This is running now. Cancelling also stops its work.",
  confirmCancel: "Stop and cancel",
  keep: "Keep it",
  deliveryModes: "How finished work is delivered",
  deliveryLater: "A change applies to work finished from now on.",
  everyProject: "All projects",
  followCommon: "Same as all projects",
  unknownMode: "A newer choice (update Ferryx to see it)",
  deliveries: "Deliveries",
  deliveriesFinished: "Finished deliveries",
  yes: "Yes",
  no: "No",
  confirmNo: "Do not deliver",
  declineWarning: "Saying no ends this delivery. The work is kept, but it is not delivered.",
  back: "Go back",
  retry: "Try delivering again",
  pullRequest: "Open the pull request",
} as const;

const DELIVERY_MODE_LABELS: Record<DeliveryMode, string> = {
  local: "Merge on this computer only",
  local_push: "Merge and push",
  pr: "Pull request, merged once CI is green",
};

const DELIVERY_STATE_LABELS: Record<string, string> = {
  pending: "Waiting to be delivered",
  asking: "Needs your answer",
  syncing: "Bringing up to date",
  checking: "Running checks",
  reviewing: "Being reviewed",
  landing: "Merging",
  waiting_ci: "Waiting for CI",
  repairing: "Fixing a problem",
  needs_owner: "Needs you",
  delivered: "Delivered",
  declined: "Not delivered",
};
const DELIVERY_STATE_UNKNOWN = "In a newer step (update Ferryx to see it)";

function modeLabel(mode: string): string {
  return mode in DELIVERY_MODE_LABELS ? DELIVERY_MODE_LABELS[mode as DeliveryMode] : ORCHESTRATION_COPY.unknownMode;
}

/** By the hub's priority number: the lowest starts first. */
const PRIORITY_LABELS = ["Highest", "High", "Normal", "Low"];

const BACKLOG_STATE_LABELS: Record<BacklogItemState, string> = {
  queued: "Waiting to start",
  started: "In progress",
  question: "Needs your answer",
};

const RULE_LABELS: Record<string, string> = {
  push_branch: "Push a branch",
  open_pr: "Open a pull request",
  merge: "Merge",
  deploy: "Deploy",
  delete: "Delete",
  spend: "Spend money",
};

const FOCUS = "focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
const HEADING = "text-xs font-medium uppercase tracking-wide text-muted-foreground";

function words(value: string): string {
  return value.replace(/_/g, " ");
}

type Save = (operation: OrchestrationOp) => void;

/** The hub's refusal of a change, kept beside what it was about; `id` is null for a section setting. */
type Refusal = { readonly section: "backlog" | "deliveries" | "modes"; readonly id: string | null; readonly message: string };

function refusalPlace(operation: OrchestrationOp): Omit<Refusal, "message"> | null {
  switch (operation.op) {
    case "setBacklogPriority":
    case "cancelBacklogItem":
    case "answerBacklogItem":
      return { section: "backlog", id: operation.itemId };
    case "setBacklogPaused":
    case "setBacklogLimit":
      return { section: "backlog", id: null };
    case "answerDelivery":
    case "retryDelivery":
      return { section: "deliveries", id: operation.goalId };
    case "setDelivery":
      return { section: "modes", id: operation.projectId };
    default:
      return null;
  }
}

export function OrchestrationPanel({
  client,
  changed,
  surface,
  touch = false,
  messengers,
}: {
  readonly client: UnifiedSupervisorClient;
  /** A new value (the supervisor snapshot's view) refetches. */
  readonly changed: unknown;
  readonly surface: SupervisorSurface;
  readonly touch?: boolean;
  /** The hub's own list; undefined (an older hub) shows none. */
  readonly messengers?: readonly HubMessenger[];
}) {
  const [view, setView] = useState<OrchestrationView | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState(false);
  // Kept until the next change, so the refetch that follows a stop does not hide it.
  const [unstopped, setUnstopped] = useState("");
  const [refusal, setRefusal] = useState<Refusal | null>(null);
  // The phone rebuilds its client on each render; a ref keeps that from refetching forever.
  const clientRef = useRef(client);
  clientRef.current = client;
  const latest = useRef(0);

  const call = useCallback(
    async (operation: OrchestrationOp) => {
      const sequence = ++latest.current;
      const writes = operation.op !== "view";
      if (writes) {
        setPending(true);
        setRefusal(null);
      }
      const result = await clientRef.current.request(orchestrationEnvelope(surface, operation));
      if (writes) setPending(false);
      // A write's answer is never dropped: its refusal has no later fetch to report it.
      if (!writes && sequence !== latest.current) return;
      if (result.kind === "error") {
        const place = refusalPlace(operation);
        if (place) {
          setRefusal({ ...place, message: result.message });
          // The refusal may be that the item moved on: show it as it is now.
          void call({ op: "view" });
          return;
        }
        setError(!writes && result.message.startsWith("unknown action") ? ORCHESTRATION_COPY.unsupported : result.message);
        return;
      }
      const next = parseOrchestration(result.value);
      setError(next ? null : ORCHESTRATION_COPY.unsupported);
      if (writes) setUnstopped(Array.isArray(result.value.stopFailures) ? result.value.stopFailures.join("; ") : "");
      if (next) setView(next);
      if (writes) clientRef.current.refresh();
    },
    [surface],
  );

  useEffect(() => {
    void call({ op: "view" });
  }, [call, changed]);

  const save: Save = (operation) => void call(operation);
  const control = cn(
    "rounded-md border border-border bg-card px-2 text-foreground disabled:opacity-50",
    FOCUS,
    touch ? "min-h-11 text-sm" : "h-7 text-xs",
  );
  const button = cn(control, "shrink-0 font-semibold hover:bg-accent");
  const label = (harnessId: string) => view?.harnesses.find((harness) => harness.id === harnessId)?.label ?? harnessId;

  return (
    <section aria-label={ORCHESTRATION_COPY.title} data-testid="orchestration-panel" className={cn("flex min-w-0 flex-col gap-3", touch ? "text-sm" : "text-xs")}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2 className={HEADING}>{ORCHESTRATION_COPY.title}</h2>
        {view && !view.stoppedAt ? (
          <button type="button" disabled={pending} onClick={() => save({ op: "stop" })} className={cn(button, "text-status-warning")}>
            {ORCHESTRATION_COPY.stop}
          </button>
        ) : null}
      </div>
      {view?.stoppedAt ? (
        <div role="status" className="flex flex-wrap items-center gap-2 rounded-xl border border-border bg-card px-3.5 py-2.5">
          <p className="min-w-0 flex-1 font-semibold text-foreground">{ORCHESTRATION_COPY.stopped}</p>
          <button type="button" disabled={pending} onClick={() => save({ op: "resume" })} className={button}>
            {ORCHESTRATION_COPY.resume}
          </button>
        </div>
      ) : null}
      {unstopped ? <p role="alert" className="break-words text-status-warning">{`Some runs could not be stopped: ${unstopped}`}</p> : null}
      {error ? (
        <div role="alert" className="flex flex-wrap items-center gap-2 text-status-warning">
          <p className="min-w-0 flex-1">{error}</p>
          <button type="button" onClick={() => save({ op: "view" })} className={button}>
            {ORCHESTRATION_COPY.tryAgain}
          </button>
        </div>
      ) : null}
      {!view ? (
        error ? null : <p role="status" className="text-muted-foreground">{ORCHESTRATION_COPY.loading}</p>
      ) : (
        <>
          <CoreLine core={view.core} label={label} />
          {view.parents.length === 0 ? (
            <p className="text-muted-foreground">{ORCHESTRATION_COPY.empty}</p>
          ) : (
            <ul className="flex flex-col gap-2">
              {view.parents.map((parent) => (
                <li key={parent.goalId} data-testid="orchestration-goal" className="rounded-xl border border-border bg-card p-3">
                  <GoalLines goal={parent} label={label} />
                  <ul aria-label={`Parts of ${parent.title}`} className="mt-2 flex flex-col gap-2 border-l border-border pl-3">
                    {parent.parts.map((part) => (
                      <li key={part.goalId} data-testid="orchestration-part">
                        <GoalLines goal={part} label={label} tag={part.role === "review" ? "Review" : part.key} />
                        {part.writeScope.length > 0 ? (
                          <p className="truncate text-muted-foreground">{`Changes ${part.writeScope.join(", ")}`}</p>
                        ) : null}
                      </li>
                    ))}
                  </ul>
                </li>
              ))}
            </ul>
          )}
          {view.deliveries ? (
            <Deliveries
              deliveries={view.deliveries}
              projects={view.projects}
              refusal={refusal?.section === "deliveries" ? refusal : null}
              save={save}
              pending={pending}
              button={button}
              touch={touch}
            />
          ) : null}
          {view.backlog ? (
            <Backlog backlog={view.backlog} refusal={refusal?.section === "backlog" ? refusal : null} save={save} pending={pending} control={control} button={button} />
          ) : null}
          {view.deliveryModes ? (
            <Disclosure title={ORCHESTRATION_COPY.deliveryModes} touch={touch}>
              <DeliveryModes
                modes={view.deliveryModes}
                projects={view.projects}
                refusal={refusal?.section === "modes" ? refusal : null}
                save={save}
                pending={pending}
                control={control}
              />
            </Disclosure>
          ) : null}
          <Disclosure title={ORCHESTRATION_COPY.harnesses} touch={touch}>
            <Harnesses view={view} save={save} pending={pending} control={control} button={button} />
          </Disclosure>
          <Disclosure title={ORCHESTRATION_COPY.limits} touch={touch}>
            <Limits view={view} save={save} pending={pending} control={control} button={button} label={label} />
          </Disclosure>
          <Disclosure title={ORCHESTRATION_COPY.rules} touch={touch}>
            <Rules view={view} save={save} pending={pending} control={control} />
          </Disclosure>
          <Disclosure title={ORCHESTRATION_COPY.usage} touch={touch}>
            <p className="text-muted-foreground">{`${view.usage.tokensToday.toLocaleString("en-US")} tokens used today.`}</p>
            {(
              [
                ["goal", "Tokens per goal", view.usage.goalLimit],
                ["day", "Tokens per day", view.usage.dayLimit],
              ] as const
            ).map(([scope, name, value]) => (
              <NumberSetting
                key={scope}
                label={name}
                value={value}
                disabled={pending}
                control={control}
                button={button}
                onSave={(maxTokens) => save({ op: "setUsageLimit", scope, maxTokens })}
              />
            ))}
          </Disclosure>
          {messengers ? (
            <Disclosure title={ORCHESTRATION_COPY.messengers} touch={touch}>
              {messengers.length === 0 ? <p className="text-muted-foreground">{ORCHESTRATION_COPY.noMessengers}</p> : null}
              <ul className="flex flex-col gap-1.5">
                {messengers.map((messenger) => (
                  <li key={messenger.id} data-testid="orchestration-messenger">
                    <p className="font-semibold text-foreground">{messenger.id}</p>
                    <p className="text-muted-foreground">
                      {messenger.buttons ? "Answers with buttons" : "Answers by number"}
                      {messenger.maxText === null ? "" : `; up to ${messenger.maxText.toLocaleString("en-US")} characters per message`}
                    </p>
                  </li>
                ))}
              </ul>
            </Disclosure>
          ) : null}
        </>
      )}
    </section>
  );
}

function CoreLine({ core, label }: { core: OrchestrationView["core"]; label: (id: string) => string }) {
  const name = core.core ? label(core.core) : "";
  const why = core.reason ?? "no reason reported";
  const line = {
    none: ORCHESTRATION_COPY.noCore,
    running: `Core ${name} is running.`,
    fallback: `Core ${name} is stopped (${why}); the fallback ${core.fallback ? label(core.fallback) : ""} is in use.`,
    stopped: `Core ${name} is stopped: ${why}`,
  }[core.state];
  const warning = core.state === "fallback" || core.state === "stopped";
  return (
    <p role="status" data-testid="orchestration-core" data-state={core.state} className={cn("break-words", warning ? "text-status-warning" : "text-muted-foreground")}>
      {line}
    </p>
  );
}

function GoalLines({ goal, label, tag }: { goal: OrchestrationGoal; label: (id: string) => string; tag?: string }) {
  const facts = [
    words(goal.runState),
    goal.run ? label(goal.run.harnessId) : null,
    goal.run?.accountId || null,
    goal.run ? `attempt ${goal.run.attempt}` : null,
    goal.run && goal.run.state !== goal.runState ? `run ${words(goal.run.state)}` : null,
  ].filter(Boolean);
  return (
    <div className="min-w-0">
      <p className="break-words font-semibold text-foreground">
        {tag ? <span className="mr-1.5 rounded bg-muted px-1 font-medium text-muted-foreground">{tag}</span> : null}
        {goal.title}
      </p>
      <p className="text-muted-foreground">{facts.join(" · ")}</p>
      {goal.waitingOn.length > 0 ? <p className="text-muted-foreground">{`Waiting for ${goal.waitingOn.join(", ")}`}</p> : null}
      {goal.reason ? <p className={cn("break-words", goal.run?.state === "failed" ? "text-status-warning" : "text-muted-foreground")}>{goal.reason}</p> : null}
    </div>
  );
}

function Disclosure({ title, touch, children }: { title: string; touch: boolean; children: ReactNode }) {
  return (
    <details className="rounded-xl border border-border bg-card px-3">
      <summary className={cn("cursor-pointer font-semibold text-foreground", FOCUS, touch ? "py-3" : "py-2")}>{title}</summary>
      <div className="flex flex-col gap-2 pb-3">{children}</div>
    </details>
  );
}

type SettingsProps = {
  readonly view: OrchestrationView;
  readonly save: Save;
  readonly pending: boolean;
  readonly control: string;
};

function abilities(harness: OrchestrationHarness): string {
  const named = [
    harness.steer ? "steering" : null,
    harness.resume ? "resume" : null,
    harness.images ? "images" : null,
    harness.mcp ? "MCP tools" : null,
  ].filter(Boolean);
  const models = harness.models.length > 0 ? `; models: ${harness.models.join(", ")}` : "";
  return `${named.length > 0 ? `Supports ${named.join(", ")}` : "Reports no extra abilities"}${models}`;
}

function Harnesses({ view, save, pending, control, button }: SettingsProps & { button: string }) {
  const { core, coreModel, fallback, fallbackModel } = view.core;
  const setCore = (next: Partial<Extract<OrchestrationOp, { op: "setCore" }>>) =>
    save({ op: "setCore", core, coreModel, fallback, fallbackModel, ...next });
  const model = (name: string, harnessId: string | null, value: string | null, onPick: (next: string | null) => void) =>
    harnessId ? (
      <ModelSetting
        key={`${name}\n${harnessId}`}
        label={name}
        models={view.harnesses.find((harness) => harness.id === harnessId)?.models ?? []}
        value={value}
        disabled={pending}
        control={control}
        button={button}
        onSave={onPick}
      />
    ) : null;
  const select = (name: string, value: string | null, none: string, required: boolean, onPick: (next: string | null) => void) => (
    <label className="flex flex-wrap items-center justify-between gap-2 text-foreground">
      <span>{name}</span>
      <select className={cn(control, "max-w-full")} disabled={pending} value={value ?? ""} onChange={(event) => onPick(event.target.value || null)}>
        <option value="" disabled={required && value !== null}>{none}</option>
        {view.harnesses.map((harness) => (
          <option key={harness.id} value={harness.id} disabled={!harness.available}>
            {harness.available ? harness.label : `${harness.label} (unavailable)`}
          </option>
        ))}
        {value && !view.harnesses.some((harness) => harness.id === value) ? (
          <option value={value}>{`${value} (not registered)`}</option>
        ) : null}
      </select>
    </label>
  );
  return (
    <>
      {view.harnessError ? <p role="alert" className="text-status-warning">{view.harnessError}</p> : null}
      {view.harnesses.length === 0 && !view.harnessError ? <p className="text-muted-foreground">{ORCHESTRATION_COPY.noHarnesses}</p> : null}
      {select(ORCHESTRATION_COPY.core, core, ORCHESTRATION_COPY.notChosen, true, (next) =>
        setCore({ core: next, coreModel: null, ...(next === fallback ? { fallback: null, fallbackModel: null } : {}) }),
      )}
      {model(ORCHESTRATION_COPY.coreModel, core, coreModel, (next) => setCore({ coreModel: next }))}
      {select(ORCHESTRATION_COPY.fallback, fallback, ORCHESTRATION_COPY.noFallback, false, (next) =>
        setCore({ fallback: next, fallbackModel: null }),
      )}
      {model(ORCHESTRATION_COPY.fallbackModel, fallback, fallbackModel, (next) => setCore({ fallbackModel: next }))}
      <ul className="flex flex-col gap-1.5">
        {view.harnesses.map((harness) => (
          <li key={harness.id} data-testid="orchestration-harness">
            <p className="font-semibold text-foreground">{harness.label}</p>
            <p className="break-words text-muted-foreground">{abilities(harness)}</p>
            {harness.available ? null : (
              <p className="break-words text-status-warning">{`Unavailable: ${harness.unavailableReason ?? "no reason reported"}`}</p>
            )}
            <TextSetting
              label={`${harness.label} program`}
              placeholder={ORCHESTRATION_COPY.programDefault}
              value={view.bins.find((bin) => bin.harnessId === harness.id)?.path ?? null}
              disabled={pending}
              control={control}
              button={button}
              onSave={(path) => save({ op: "setBin", harnessId: harness.id, path })}
            />
          </li>
        ))}
      </ul>
    </>
  );
}

/** The harness's reported models; a harness that reports none takes a typed id. */
function ModelSetting({
  label,
  models,
  value,
  disabled,
  control,
  button,
  onSave,
}: {
  label: string;
  models: string[];
  value: string | null;
  disabled: boolean;
  control: string;
  button: string;
  onSave: (value: string | null) => void;
}) {
  if (models.length > 0) {
    return (
      <label className="flex flex-wrap items-center justify-between gap-2 text-foreground">
        <span>{label}</span>
        <select className={cn(control, "max-w-full")} disabled={disabled} value={value ?? ""} onChange={(event) => onSave(event.target.value || null)}>
          <option value="">{ORCHESTRATION_COPY.modelDefault}</option>
          {(value && !models.includes(value) ? [...models, value] : models).map((model) => (
            <option key={model} value={model}>
              {model}
            </option>
          ))}
        </select>
      </label>
    );
  }
  return (
    <TextSetting label={label} placeholder={ORCHESTRATION_COPY.modelDefault} value={value} disabled={disabled} control={control} button={button} onSave={onSave} />
  );
}

/** A typed value, or empty for what the placeholder says. Saved on submit. */
function TextSetting({
  label,
  placeholder,
  value,
  disabled,
  control,
  button,
  onSave,
}: {
  label: string;
  placeholder: string;
  value: string | null;
  disabled: boolean;
  control: string;
  button: string;
  onSave: (value: string | null) => void;
}) {
  const [draft, setDraft] = useState(value ?? "");
  useEffect(() => setDraft(value ?? ""), [value]);
  const next = draft.trim() || null;
  return (
    <form
      className="flex flex-wrap items-center gap-2 text-foreground"
      onSubmit={(event) => {
        event.preventDefault();
        onSave(next);
      }}
    >
      <label className="flex min-w-0 flex-1 flex-wrap items-center justify-between gap-2">
        <span>{label}</span>
        <input className={cn(control, "min-w-0 max-w-full")} placeholder={placeholder} value={draft} onChange={(event) => setDraft(event.target.value)} />
      </label>
      <button type="submit" aria-label={`Save ${label}`} disabled={disabled || next === value} className={button}>
        Save
      </button>
    </form>
  );
}

/** A positive whole number, or empty for no limit unless `required`. Saved on submit. */
function NumberSetting({
  label,
  value,
  disabled,
  control,
  button,
  required = false,
  onSave,
}: {
  label: string;
  value: number | null;
  disabled: boolean;
  control: string;
  button: string;
  required?: boolean;
  onSave: (value: number | null) => void;
}) {
  const [draft, setDraft] = useState(value === null ? "" : String(value));
  useEffect(() => setDraft(value === null ? "" : String(value)), [value]);
  const next = draft.trim() === "" ? null : Number(draft);
  const valid = next === null ? !required : Number.isSafeInteger(next) && next > 0;
  return (
    <form
      className="flex flex-wrap items-center gap-2 text-foreground"
      onSubmit={(event) => {
        event.preventDefault();
        if (valid) onSave(next);
      }}
    >
      <label className="flex min-w-0 flex-1 flex-wrap items-center justify-between gap-2">
        <span className="break-words">{label}</span>
        <input
          className={cn(control, "w-28")}
          inputMode="numeric"
          placeholder={required ? undefined : "No limit"}
          aria-invalid={!valid}
          value={draft}
          onChange={(event) => setDraft(event.target.value)}
        />
      </label>
      <button type="submit" aria-label={`Save ${label}`} disabled={disabled || !valid || next === value} className={button}>
        Save
      </button>
    </form>
  );
}

function Backlog({
  backlog,
  refusal,
  save,
  pending,
  control,
  button,
}: {
  backlog: OrchestrationBacklog;
  refusal: Refusal | null;
  save: Save;
  pending: boolean;
  control: string;
  button: string;
}) {
  // A refusal whose item has left the list still has to be read.
  const loose = refusal && !backlog.items.some((item) => item.itemId === refusal.id) ? refusal.message : null;
  return (
    <section aria-label={ORCHESTRATION_COPY.backlog} data-testid="orchestration-backlog" className="flex min-w-0 flex-col gap-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className={HEADING}>{ORCHESTRATION_COPY.backlog}</h3>
        <button type="button" disabled={pending} onClick={() => save({ op: "setBacklogPaused", paused: !backlog.paused })} className={button}>
          {backlog.paused ? ORCHESTRATION_COPY.backlogResume : ORCHESTRATION_COPY.backlogPause}
        </button>
      </div>
      {backlog.blockedReason ? (
        <p role="status" data-testid="backlog-blocked" className="break-words text-status-warning">{backlog.blockedReason}</p>
      ) : null}
      {loose ? <p role="alert" className="break-words text-status-warning">{loose}</p> : null}
      {backlog.items.length === 0 ? (
        <p className="text-muted-foreground">{ORCHESTRATION_COPY.backlogEmpty}</p>
      ) : (
        <ol className="flex flex-col gap-2">
          {backlog.items.map((item) => (
            <BacklogEntry
              key={item.itemId}
              item={item}
              refused={refusal?.id === item.itemId ? refusal.message : null}
              save={save}
              pending={pending}
              control={control}
              button={button}
            />
          ))}
        </ol>
      )}
      <NumberSetting
        required
        label={ORCHESTRATION_COPY.backlogLimit}
        value={backlog.maxOpen}
        disabled={pending}
        control={control}
        button={button}
        onSave={(maxOpen) => {
          if (maxOpen !== null) save({ op: "setBacklogLimit", maxOpen });
        }}
      />
    </section>
  );
}

function BacklogEntry({
  item,
  refused,
  save,
  pending,
  control,
  button,
}: {
  item: OrchestrationBacklogItem;
  refused: string | null;
  save: Save;
  pending: boolean;
  control: string;
  button: string;
}) {
  const [confirming, setConfirming] = useState(false);
  const cancelButton = useRef<HTMLButtonElement>(null);
  const running = item.state === "started";
  const cancel = () => save({ op: "cancelBacklogItem", itemId: item.itemId });
  return (
    <li data-testid="backlog-item" className="flex min-w-0 flex-col gap-2 rounded-xl border border-border bg-card p-3">
      <div className="min-w-0">
        <p className="break-words font-semibold text-foreground">{item.title}</p>
        <p className="break-words text-muted-foreground">{[item.projectName, BACKLOG_STATE_LABELS[item.state]].filter(Boolean).join(" · ")}</p>
      </div>
      {/* A waiting item's reason is history (an earlier failure or the owner's own answer). */}
      {item.reason && item.state !== "queued" ? <p className="break-words text-status-warning">{item.reason}</p> : null}
      {item.state === "question" ? (
        <BacklogAnswer item={item} save={save} pending={pending} control={control} button={button} />
      ) : null}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <label className="flex items-center gap-2 text-foreground">
          <span>{ORCHESTRATION_COPY.priority}</span>
          <select
            aria-label={`${ORCHESTRATION_COPY.priority} of ${item.title}`}
            className={control}
            disabled={pending}
            value={item.priority}
            onChange={(event) => save({ op: "setBacklogPriority", itemId: item.itemId, priority: Number(event.target.value) })}
          >
            {PRIORITY_LABELS.map((name, priority) => (
              <option key={name} value={priority}>
                {name}
              </option>
            ))}
          </select>
        </label>
        <button
          ref={cancelButton}
          type="button"
          aria-label={`${ORCHESTRATION_COPY.cancel} ${item.title}`}
          aria-expanded={running ? confirming : undefined}
          disabled={pending}
          onClick={running ? () => setConfirming(true) : cancel}
          className={button}
        >
          {ORCHESTRATION_COPY.cancel}
        </button>
      </div>
      {running && confirming ? (
        <div role="group" aria-label={`${ORCHESTRATION_COPY.cancel} ${item.title}`} className="flex flex-wrap items-center gap-2">
          <p className="min-w-0 basis-full text-status-warning">{ORCHESTRATION_COPY.cancelRunning}</p>
          <button
            type="button"
            disabled={pending}
            onClick={() => {
              setConfirming(false);
              cancel();
            }}
            className={cn(button, "text-status-warning")}
          >
            {ORCHESTRATION_COPY.confirmCancel}
          </button>
          <button
            type="button"
            onClick={() => {
              setConfirming(false);
              cancelButton.current?.focus();
            }}
            className={button}
          >
            {ORCHESTRATION_COPY.keep}
          </button>
        </div>
      ) : null}
      {refused ? <p role="alert" className="break-words text-status-warning">{refused}</p> : null}
    </li>
  );
}

/** Mounted only while the item asks, so the typed answer outlives refreshes and ends with the question. */
function BacklogAnswer({
  item,
  save,
  pending,
  control,
  button,
}: {
  item: OrchestrationBacklogItem;
  save: Save;
  pending: boolean;
  control: string;
  button: string;
}) {
  const [draft, setDraft] = useState("");
  const answer = draft.trim();
  return (
    <form
      className="flex flex-wrap items-center gap-2"
      onSubmit={(event) => {
        event.preventDefault();
        if (answer && !pending) save({ op: "answerBacklogItem", itemId: item.itemId, text: answer });
      }}
    >
      <input
        aria-label={`${ORCHESTRATION_COPY.answer} for ${item.title}`}
        placeholder={ORCHESTRATION_COPY.answer}
        className={cn(control, "min-w-0 flex-1")}
        value={draft}
        onChange={(event) => setDraft(event.target.value)}
      />
      <button type="submit" aria-label={`${ORCHESTRATION_COPY.send} answer for ${item.title}`} disabled={pending || !answer} className={button}>
        {ORCHESTRATION_COPY.send}
      </button>
    </form>
  );
}

function DeliveryModes({
  modes,
  projects,
  refusal,
  save,
  pending,
  control,
}: {
  modes: NonNullable<OrchestrationView["deliveryModes"]>;
  projects: OrchestrationView["projects"];
  refusal: Refusal | null;
  save: Save;
  pending: boolean;
  control: string;
}) {
  const common = modes.find((rule) => rule.projectId === "")?.mode ?? "local";
  const row = (projectId: string, name: string, value: string, follow: string | null) => (
    <div key={projectId} className="flex min-w-0 flex-col gap-1">
      <label className="flex min-w-0 flex-wrap items-center justify-between gap-2 text-foreground">
        <span className="min-w-0 break-words">{name}</span>
        <select
          aria-label={name}
          className={cn(control, "min-w-0 max-w-full")}
          disabled={pending}
          value={value}
          onChange={(event) => save({ op: "setDelivery", projectId, mode: (event.target.value || null) as DeliveryMode | null })}
        >
          {follow === null ? null : <option value="">{follow}</option>}
          {Object.entries(DELIVERY_MODE_LABELS).map(([mode, label]) => (
            <option key={mode} value={mode}>
              {label}
            </option>
          ))}
          {value && !(value in DELIVERY_MODE_LABELS) ? (
            <option value={value} disabled>{ORCHESTRATION_COPY.unknownMode}</option>
          ) : null}
        </select>
      </label>
      {refusal?.id === projectId ? <p role="alert" className="break-words text-status-warning">{refusal.message}</p> : null}
    </div>
  );
  return (
    <>
      <p className="text-muted-foreground">{ORCHESTRATION_COPY.deliveryLater}</p>
      {row("", ORCHESTRATION_COPY.everyProject, common, null)}
      {projects.map((project) =>
        row(
          project.projectId,
          project.name,
          project.deliveryModeSet ?? "",
          project.deliveryModeSet === null && project.deliveryMode
            ? `${ORCHESTRATION_COPY.followCommon}: ${modeLabel(project.deliveryMode)}`
            : ORCHESTRATION_COPY.followCommon,
        ),
      )}
      {refusal && refusal.id !== "" && !projects.some((project) => project.projectId === refusal.id) ? (
        <p role="alert" className="break-words text-status-warning">{refusal.message}</p>
      ) : null}
    </>
  );
}

const waitsForOwner = (delivery: OrchestrationDelivery) => delivery.canAnswer || delivery.canRetry;
const isFinished = (delivery: OrchestrationDelivery) =>
  !waitsForOwner(delivery) && (delivery.state === "delivered" || delivery.state === "declined");

function Deliveries({
  deliveries,
  projects,
  refusal,
  save,
  pending,
  button,
  touch,
}: {
  deliveries: OrchestrationDelivery[];
  projects: OrchestrationView["projects"];
  refusal: Refusal | null;
  save: Save;
  pending: boolean;
  button: string;
  touch: boolean;
}) {
  const finished = deliveries.filter(isFinished);
  // Stable: within each group the hub's newest-first order stays.
  const open = deliveries
    .filter((delivery) => !isFinished(delivery))
    .sort((left, right) => Number(waitsForOwner(right)) - Number(waitsForOwner(left)));
  // A refusal whose delivery is no longer shown open still has to be read.
  const loose = refusal && !open.some((delivery) => delivery.goalId === refusal.id) ? refusal.message : null;
  if (deliveries.length === 0 && !loose) return null;
  const entry = (delivery: OrchestrationDelivery) => (
    <DeliveryEntry
      key={delivery.goalId}
      delivery={delivery}
      project={projects.find((project) => project.projectId === delivery.projectId)?.name ?? null}
      refused={refusal?.id === delivery.goalId ? refusal.message : null}
      save={save}
      pending={pending}
      button={button}
    />
  );
  return (
    <section aria-label={ORCHESTRATION_COPY.deliveries} data-testid="orchestration-deliveries" className="flex min-w-0 flex-col gap-2">
      <h3 className={HEADING}>{ORCHESTRATION_COPY.deliveries}</h3>
      {loose ? <p role="alert" className="break-words text-status-warning">{loose}</p> : null}
      {open.length > 0 ? <ul className="flex flex-col gap-2">{open.map(entry)}</ul> : null}
      {finished.length > 0 ? (
        <Disclosure title={`${ORCHESTRATION_COPY.deliveriesFinished} (${finished.length})`} touch={touch}>
          <ul className="flex flex-col gap-2 text-muted-foreground">{finished.map(entry)}</ul>
        </Disclosure>
      ) : null}
    </section>
  );
}

function DeliveryEntry({
  delivery,
  project,
  refused,
  save,
  pending,
  button,
}: {
  delivery: OrchestrationDelivery;
  project: string | null;
  refused: string | null;
  save: Save;
  pending: boolean;
  button: string;
}) {
  const waiting = waitsForOwner(delivery);
  const finished = isFinished(delivery);
  const safe = delivery.prUrl ? safeExternalUrl(delivery.prUrl) : null;
  // The app opens https and mailto only; a pull request is never a mail address.
  const link = safe?.startsWith("https:") ? safe : null;
  const where = delivery.state === "delivered" ? [delivery.target, delivery.mergedCommit?.slice(0, 12)].filter(Boolean).join(" · ") : "";
  return (
    <li
      data-testid="delivery-item"
      data-waiting={waiting}
      className={cn("flex min-w-0 flex-col gap-1.5", finished ? null : "rounded-xl border bg-card p-3", waiting ? "border-status-warning" : "border-border")}
    >
      <p className={cn("break-words", finished ? null : "font-semibold text-foreground")}>{delivery.title}</p>
      <p className={cn("break-words", waiting ? "font-semibold text-status-warning" : "text-muted-foreground")}>
        {[project, DELIVERY_STATE_LABELS[delivery.state] ?? DELIVERY_STATE_UNKNOWN].filter(Boolean).join(" · ")}
      </p>
      {delivery.reason ? <p className="break-words text-muted-foreground">{delivery.reason}</p> : null}
      {where ? <p className="break-all text-muted-foreground">{where}</p> : null}
      {link ? (
        <a
          href={link}
          target="_blank"
          rel="noopener noreferrer"
          aria-label={`${ORCHESTRATION_COPY.pullRequest} for ${delivery.title}`}
          onClick={handleExternalLinkClick}
          className={cn("self-start underline", FOCUS)}
        >
          {ORCHESTRATION_COPY.pullRequest}
        </a>
      ) : null}
      {delivery.canAnswer ? (
        // A new question (open, then merge) starts unconfirmed.
        <DeliveryQuestion key={delivery.reason} delivery={delivery} save={save} pending={pending} button={button} />
      ) : null}
      {delivery.canRetry ? (
        <button
          type="button"
          aria-label={`${ORCHESTRATION_COPY.retry}: ${delivery.title}`}
          disabled={pending}
          onClick={() => save({ op: "retryDelivery", goalId: delivery.goalId })}
          className={cn(button, "self-start")}
        >
          {ORCHESTRATION_COPY.retry}
        </button>
      ) : null}
      {refused ? <p role="alert" className="break-words text-status-warning">{refused}</p> : null}
    </li>
  );
}

/** Yes answers at once; no ends the delivery for good, so it asks first. */
function DeliveryQuestion({
  delivery,
  save,
  pending,
  button,
}: {
  delivery: OrchestrationDelivery;
  save: Save;
  pending: boolean;
  button: string;
}) {
  const [declining, setDeclining] = useState(false);
  const noButton = useRef<HTMLButtonElement>(null);
  const answer = (approve: boolean) => save({ op: "answerDelivery", goalId: delivery.goalId, approve });
  return (
    <>
      <div className="flex flex-wrap items-center gap-2">
        <button type="button" aria-label={`${ORCHESTRATION_COPY.yes}, deliver ${delivery.title}`} disabled={pending} onClick={() => answer(true)} className={button}>
          {ORCHESTRATION_COPY.yes}
        </button>
        <button ref={noButton} type="button" aria-label={`${ORCHESTRATION_COPY.no}, do not deliver ${delivery.title}`} aria-expanded={declining} disabled={pending} onClick={() => setDeclining(true)} className={button}>
          {ORCHESTRATION_COPY.no}
        </button>
      </div>
      {declining ? (
        <div role="group" aria-label={`${ORCHESTRATION_COPY.confirmNo}: ${delivery.title}`} className="flex flex-wrap items-center gap-2">
          <p className="min-w-0 basis-full text-status-warning">{ORCHESTRATION_COPY.declineWarning}</p>
          <button
            type="button"
            disabled={pending}
            onClick={() => {
              setDeclining(false);
              answer(false);
            }}
            className={cn(button, "text-status-warning")}
          >
            {ORCHESTRATION_COPY.confirmNo}
          </button>
          <button
            type="button"
            onClick={() => {
              setDeclining(false);
              noButton.current?.focus();
            }}
            className={button}
          >
            {ORCHESTRATION_COPY.back}
          </button>
        </div>
      ) : null}
    </>
  );
}

function Limits({ view, save, pending, control, button, label }: SettingsProps & { button: string; label: (id: string) => string }) {
  const [harnessId, setHarnessId] = useState("");
  const [accountId, setAccountId] = useState("");
  const rows = [
    ...view.harnesses.map((harness) => ({ harnessId: harness.id, accountId: "" })),
    ...view.limits.filter((limit) => limit.accountId !== "" || !view.harnesses.some((harness) => harness.id === limit.harnessId)),
  ];
  return (
    <>
      <p className="text-muted-foreground">Runs at once. A full limit queues the work; it never fails.</p>
      {rows.length === 0 ? <p className="text-muted-foreground">{ORCHESTRATION_COPY.noHarnesses}</p> : null}
      {rows.map((row) => (
        <NumberSetting
          key={`${row.harnessId}\n${row.accountId}`}
          label={row.accountId ? `${label(row.harnessId)}, account ${row.accountId}` : label(row.harnessId)}
          value={view.limits.find((limit) => limit.harnessId === row.harnessId && limit.accountId === row.accountId)?.maxRunning ?? null}
          disabled={pending}
          control={control}
          button={button}
          onSave={(maxRunning) => save({ op: "setLimit", harnessId: row.harnessId, accountId: row.accountId, maxRunning })}
        />
      ))}
      {view.harnesses.length > 0 ? (
        <form
          className="flex flex-wrap items-center gap-2"
          onSubmit={(event) => {
            event.preventDefault();
            if (!harnessId || !accountId.trim()) return;
            // A new account row starts at one run at a time; edit it above afterwards.
            save({ op: "setLimit", harnessId, accountId: accountId.trim(), maxRunning: 1 });
            setAccountId("");
          }}
        >
          <select aria-label="Harness for an account limit" className={control} value={harnessId} onChange={(event) => setHarnessId(event.target.value)}>
            <option value="">Harness…</option>
            {view.harnesses.map((harness) => (
              <option key={harness.id} value={harness.id}>
                {harness.label}
              </option>
            ))}
          </select>
          <input aria-label="Account id" placeholder="Account id" className={cn(control, "w-32 min-w-0 flex-1")} value={accountId} onChange={(event) => setAccountId(event.target.value)} />
          <button type="submit" disabled={pending || !harnessId || !accountId.trim()} className={button}>
            Add account limit
          </button>
        </form>
      ) : null}
    </>
  );
}

function Rules({ view, save, pending, control }: SettingsProps) {
  const [projectId, setProjectId] = useState("");
  return (
    <>
      <label className="flex flex-wrap items-center justify-between gap-2 text-foreground">
        <span>Project</span>
        <select className={cn(control, "max-w-full")} value={projectId} onChange={(event) => setProjectId(event.target.value)}>
          <option value="">Every project</option>
          {view.projects.map((project) => (
            <option key={project.projectId} value={project.projectId}>
              {project.name}
            </option>
          ))}
        </select>
      </label>
      {view.ruleActions.map((action) => (
        <label key={action} className="flex flex-wrap items-center justify-between gap-2 text-foreground">
          <span>{RULE_LABELS[action] ?? words(action)}</span>
          <select
            className={control}
            disabled={pending}
            value={view.rules.find((rule) => rule.projectId === projectId && rule.action === action)?.decision ?? ""}
            onChange={(event) =>
              save({ op: "setRule", projectId, action, decision: (event.target.value || null) as RuleDecision | null })
            }
          >
            <option value="">{projectId ? "Same as every project" : "Ask (default)"}</option>
            <option value="allow">Allow</option>
            <option value="ask">Ask</option>
            <option value="deny">Deny</option>
          </select>
        </label>
      ))}
    </>
  );
}
