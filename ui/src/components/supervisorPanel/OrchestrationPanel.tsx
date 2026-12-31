// One owner command split into parts, and what bounds it: the harnesses the hub reports, the
// core choice, run limits, autonomy rules, usage limits and Stop everything / Resume. Shared by
// the desktop workspace and the phone. Every harness name comes from the hub.
import { useCallback, useEffect, useRef, useState } from "react";

import { cn } from "../../lib/cn";
import {
  orchestrationEnvelope,
  parseOrchestration,
  type OrchestrationGoal,
  type OrchestrationHarness,
  type OrchestrationOp,
  type OrchestrationView,
  type RuleDecision,
  type SupervisorSurface,
  type UnifiedSupervisorClient,
} from "../../lib/unifiedSupervisor";
import { isSupervisorConnectionFailure, useReconnectRetry } from "../../lib/supervisorConnection";
import { plainError, userFacingError, type PlainError } from "../../lib/userFacingError";
import type { HubMessenger } from "../../lib/supervisorModel";
import { ErrorNote } from "../ui/ErrorNote";
import { Backlog } from "./BacklogSection";
import { Deliveries, DeliveryModes } from "./DeliveriesSection";
import { SupervisorReconnecting } from "./SupervisorReconnecting";
import { Disclosure, FOCUS, HEADING, NumberSetting, type Refusal, type Save } from "./orchestrationParts";
import { localized, tr } from "../../mail/app/i18n/language";

const ORCHESTRATION_EN = {
  title: "Agents and parts",
  loading: "Loading agents…",
  unsupported: "The hub on this computer does not support parts yet. Update Ferryx on it.",
  empty: "No split commands yet. When one command is split into parts, they show here.",
  stop: "Stop everything",
  resume: "Resume",
  stopped: "Everything is stopped. Nothing starts until you resume.",
  elsewhere: "A computer that cannot be reached now may still run these scheduled jobs until it connects again:",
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
};

export const ORCHESTRATION_COPY = localized<typeof ORCHESTRATION_EN>({
  en: ORCHESTRATION_EN,
  ko: {
    title: "에이전트와 하위 작업",
    loading: "에이전트 불러오는 중…",
    unsupported: "이 컴퓨터의 허브는 아직 하위 작업을 지원하지 않습니다. 이 컴퓨터의 Ferryx를 업데이트하세요.",
    empty: "아직 나뉜 명령이 없습니다. 명령 하나가 여러 하위 작업으로 나뉘면 여기에 표시됩니다.",
    stop: "모두 중지",
    resume: "재개",
    stopped: "모두 중지했습니다. 재개하기 전에는 아무것도 시작하지 않습니다.",
    elsewhere: "지금 연결할 수 없는 컴퓨터가 다시 연결될 때까지 이 예약 작업을 계속 실행할 수도 있습니다:",
    harnesses: "하네스",
    noHarnesses: "허브에 등록된 하네스가 없습니다.",
    core: "코어",
    fallback: "대체 코어",
    notChosen: "선택 안 함",
    noFallback: "없음",
    coreModel: "코어 모델",
    fallbackModel: "대체 모델",
    modelDefault: "하네스 기본값",
    programDefault: "자동으로 찾음",
    noCore: "설정된 코어 하네스가 없습니다.",
    limits: "실행 한도",
    rules: "자율 규칙",
    usage: "사용량 한도",
    messengers: "메신저",
    noMessengers: "이 허브에는 내장 메신저가 없습니다.",
    tryAgain: "다시 시도",
  },
});

const RULE_LABELS = localized<Record<string, string>>({
  en: { push_branch: "Push a branch", open_pr: "Open a pull request", merge: "Merge", deploy: "Deploy", delete: "Delete", spend: "Spend money" },
  ko: { push_branch: "브랜치 푸시", open_pr: "풀 리퀘스트 열기", merge: "병합", deploy: "배포", delete: "삭제", spend: "비용 지출" },
});

function words(value: string): string {
  return value.replace(/_/g, " ");
}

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
  const [error, setError] = useState<PlainError | string | null>(null);
  const [lost, setLost] = useState(false);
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
      setLost(result.kind === "error" && isSupervisorConnectionFailure(result));
      if (result.kind === "error") {
        // Out of touch is only a spinner, and the view is read again until it answers.
        if (isSupervisorConnectionFailure(result)) {
          setError(null);
          return;
        }
        const place = refusalPlace(operation);
        if (place) {
          setRefusal({
            ...place,
            message: userFacingError(result, { lead: tr("Couldn't update that item.", "항목을 변경하지 못했습니다.") }),
          });
          // The refusal may be that the item moved on: show it as it is now.
          void call({ op: "view" });
          return;
        }
        setError(
          !writes && (result.code === "UNSUPPORTED" || result.code === "UNKNOWN_ACTION")
            ? ORCHESTRATION_COPY.unsupported
            : plainError(
                result,
                writes
                  ? tr("Couldn't update that setting.", "설정을 변경하지 못했습니다.")
                  : tr("Couldn't load agents.", "에이전트를 불러오지 못했습니다."),
              ),
        );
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

  useReconnectRetry(lost, () => call({ op: "view" }));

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
      {view?.stoppedAt && view.jobsElsewhere.length > 0 ? (
        <p className="break-words text-status-warning">{`${ORCHESTRATION_COPY.elsewhere} ${view.jobsElsewhere.join(", ")}`}</p>
      ) : null}
      {unstopped ? (
        <p role="alert" className="break-words text-status-warning">
          {tr(`Some runs could not be stopped: ${unstopped}`, `일부 실행을 중지하지 못했습니다: ${unstopped}`)}
        </p>
      ) : null}
      {lost ? <SupervisorReconnecting /> : null}
      {error ? (
        <div className="flex flex-wrap items-center gap-2">
          <ErrorNote error={error} className="min-w-0 flex-1 text-status-warning" />
          <button type="button" onClick={() => save({ op: "view" })} className={button}>
            {ORCHESTRATION_COPY.tryAgain}
          </button>
        </div>
      ) : null}
      {!view ? (
        error || lost ? null : <p role="status" className="text-muted-foreground">{ORCHESTRATION_COPY.loading}</p>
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
                  <ul aria-label={tr(`Parts of ${parent.title}`, `${parent.title}의 하위 작업`)} className="mt-2 flex flex-col gap-2 border-l border-border pl-3">
                    {parent.parts.map((part) => (
                      <li key={part.goalId} data-testid="orchestration-part">
                        <GoalLines goal={part} label={label} tag={part.role === "review" ? tr("Review", "리뷰") : part.key} />
                        {part.writeScope.length > 0 ? (
                          <p className="truncate text-muted-foreground">
                            {tr(`Changes ${part.writeScope.join(", ")}`, `변경 범위: ${part.writeScope.join(", ")}`)}
                          </p>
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
            <DeliveryModes
              modes={view.deliveryModes}
              projects={view.projects}
              refusal={refusal?.section === "modes" ? refusal : null}
              save={save}
              pending={pending}
              control={control}
              touch={touch}
            />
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
            <p className="text-muted-foreground">
              {tr(
                `${view.usage.tokensToday.toLocaleString("en-US")} tokens used today.`,
                `오늘 ${view.usage.tokensToday.toLocaleString("ko-KR")} 토큰을 사용했습니다.`,
              )}
            </p>
            {(
              [
                ["goal", tr("Tokens per goal", "목표당 토큰"), view.usage.goalLimit],
                ["day", tr("Tokens per day", "하루 토큰"), view.usage.dayLimit],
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
                      {messenger.buttons ? tr("Answers with buttons", "버튼으로 답변") : tr("Answers by number", "번호로 답변")}
                      {messenger.maxText === null
                        ? ""
                        : tr(
                            `; up to ${messenger.maxText.toLocaleString("en-US")} characters per message`,
                            `; 메시지당 최대 ${messenger.maxText.toLocaleString("ko-KR")}자`,
                          )}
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
  const why = core.reason ?? tr("no reason reported", "보고된 이유 없음");
  const fallbackName = core.fallback ? label(core.fallback) : "";
  const line = {
    none: ORCHESTRATION_COPY.noCore,
    running: tr(`Core ${name} is running.`, `코어 ${name}이(가) 실행 중입니다.`),
    fallback: tr(
      `Core ${name} is stopped (${why}); the fallback ${fallbackName} is in use.`,
      `코어 ${name}이(가) 중지되어(${why}) 대체 코어 ${fallbackName}을(를) 사용 중입니다.`,
    ),
    stopped: tr(`Core ${name} is stopped: ${why}`, `코어 ${name}이(가) 중지되었습니다: ${why}`),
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
    goal.run ? tr(`attempt ${goal.run.attempt}`, `${goal.run.attempt}번째 시도`) : null,
    goal.run && goal.run.state !== goal.runState ? tr(`run ${words(goal.run.state)}`, `실행 ${words(goal.run.state)}`) : null,
  ].filter(Boolean);
  return (
    <div className="min-w-0">
      <p className="break-words font-semibold text-foreground">
        {tag ? <span className="mr-1.5 rounded bg-muted px-1 font-medium text-muted-foreground">{tag}</span> : null}
        {goal.title}
      </p>
      <p className="text-muted-foreground">{facts.join(" · ")}</p>
      {goal.waitingOn.length > 0 ? (
        <p className="text-muted-foreground">
          {tr(`Waiting for ${goal.waitingOn.join(", ")}`, `대기 대상: ${goal.waitingOn.join(", ")}`)}
        </p>
      ) : null}
      {goal.reason ? <p className={cn("break-words", goal.run?.state === "failed" ? "text-status-warning" : "text-muted-foreground")}>{goal.reason}</p> : null}
    </div>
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
    harness.steer ? tr("steering", "조향") : null,
    harness.resume ? tr("resume", "재개") : null,
    harness.images ? tr("images", "이미지") : null,
    harness.mcp ? tr("MCP tools", "MCP 도구") : null,
  ].filter(Boolean);
  const models = harness.models.length > 0 ? tr(`; models: ${harness.models.join(", ")}`, `; 모델: ${harness.models.join(", ")}`) : "";
  return `${named.length > 0 ? tr(`Supports ${named.join(", ")}`, `지원 기능: ${named.join(", ")}`) : tr("Reports no extra abilities", "추가 기능 없음")}${models}`;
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
            {harness.available ? harness.label : tr(`${harness.label} (unavailable)`, `${harness.label} (사용 불가)`)}
          </option>
        ))}
        {value && !view.harnesses.some((harness) => harness.id === value) ? (
          <option value={value}>{tr(`${value} (not registered)`, `${value} (미등록)`)}</option>
        ) : null}
      </select>
    </label>
  );
  return (
    <>
      {view.harnessError ? (
        <ErrorNote
          error={plainError(view.harnessError, tr("Couldn't check harnesses.", "하네스를 확인하지 못했습니다."))}
          className="text-status-warning"
        />
      ) : null}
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
              <p className="break-words text-status-warning">
                {tr(
                  `Unavailable: ${harness.unavailableReason ?? "no reason reported"}`,
                  `사용 불가: ${harness.unavailableReason ?? "보고된 이유 없음"}`,
                )}
              </p>
            )}
            <TextSetting
              label={tr(`${harness.label} program`, `${harness.label} 프로그램`)}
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
      <button type="submit" aria-label={tr(`Save ${label}`, `${label} 저장`)} disabled={disabled || next === value} className={button}>
        {tr("Save", "저장")}
      </button>
    </form>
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
      <p className="text-muted-foreground">
        {tr(
          "Runs at once. A full limit queues the work; it never fails.",
          "동시에 실행할 수 있는 수입니다. 한도가 차면 작업이 실패하지 않고 대기열에 들어갑니다.",
        )}
      </p>
      {rows.length === 0 ? <p className="text-muted-foreground">{ORCHESTRATION_COPY.noHarnesses}</p> : null}
      {rows.map((row) => (
        <NumberSetting
          key={`${row.harnessId}\n${row.accountId}`}
          label={
            row.accountId
              ? tr(`${label(row.harnessId)}, account ${row.accountId}`, `${label(row.harnessId)}, 계정 ${row.accountId}`)
              : label(row.harnessId)
          }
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
          <select aria-label={tr("Harness for an account limit", "계정 한도에 쓸 하네스")} className={control} value={harnessId} onChange={(event) => setHarnessId(event.target.value)}>
            <option value="">{tr("Harness…", "하네스…")}</option>
            {view.harnesses.map((harness) => (
              <option key={harness.id} value={harness.id}>
                {harness.label}
              </option>
            ))}
          </select>
          <input aria-label={tr("Account id", "계정 ID")} placeholder={tr("Account id", "계정 ID")} className={cn(control, "w-32 min-w-0 flex-1")} value={accountId} onChange={(event) => setAccountId(event.target.value)} />
          <button type="submit" disabled={pending || !harnessId || !accountId.trim()} className={button}>
            {tr("Add account limit", "계정 한도 추가")}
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
        <span>{tr("Project", "프로젝트")}</span>
        <select className={cn(control, "max-w-full")} value={projectId} onChange={(event) => setProjectId(event.target.value)}>
          <option value="">{tr("Every project", "모든 프로젝트")}</option>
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
            <option value="">{projectId ? tr("Same as every project", "모든 프로젝트 설정 따르기") : tr("Ask (default)", "묻기 (기본값)")}</option>
            <option value="allow">{tr("Allow", "허용")}</option>
            <option value="ask">{tr("Ask", "묻기")}</option>
            <option value="deny">{tr("Deny", "거부")}</option>
          </select>
        </label>
      ))}
    </>
  );
}
