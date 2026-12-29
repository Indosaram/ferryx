// The panel's delivery parts: how finished work is delivered, and each delivery with what waits
// for the owner first.
import { cn } from "../../lib/cn";
import { handleExternalLinkClick, safeExternalUrl } from "../../lib/externalLinks";
import type { DeliveryMode, OrchestrationDelivery, OrchestrationView } from "../../lib/unifiedSupervisor";
import { Disclosure, FOCUS, HEADING, type Refusal, type Save } from "./orchestrationParts";
import { TwoStepConfirm } from "./TwoStepConfirm";
import { localized } from "../../mail/app/i18n/language";

const DELIVERY_COPY = localized({
  en: {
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
  stateUnknown: "In a newer step (update Ferryx to see it)",
  },
  ko: {
    deliveryModes: "끝난 작업을 전달하는 방식",
    deliveryLater: "변경 사항은 이제부터 끝나는 작업에 적용됩니다.",
    everyProject: "모든 프로젝트",
    followCommon: "모든 프로젝트 설정 따르기",
    unknownMode: "새 버전 설정 (보려면 Ferryx를 업데이트하세요)",
    deliveries: "전달",
    deliveriesFinished: "완료된 전달",
    yes: "예",
    no: "아니요",
    confirmNo: "전달하지 않기",
    declineWarning: "아니요를 누르면 이 전달을 끝냅니다. 작업은 그대로 남지만 전달하지 않습니다.",
    back: "돌아가기",
    retry: "다시 전달",
    pullRequest: "풀 리퀘스트 열기",
    stateUnknown: "새 버전 단계 (보려면 Ferryx를 업데이트하세요)",
  },
});

const DELIVERY_MODE_LABELS = localized<Record<DeliveryMode, string>>({
  en: { local: "Merge on this computer only", local_push: "Merge and push", pr: "Pull request, merged once CI is green" },
  ko: { local: "이 컴퓨터에서만 병합", local_push: "병합하고 푸시", pr: "풀 리퀘스트, CI 통과 후 병합" },
});

const DELIVERY_STATE_LABELS = localized<Record<string, string>>({
  en: {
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
  },
  ko: {
    pending: "전달 대기",
    asking: "답변 필요",
    syncing: "최신 상태로 맞추는 중",
    checking: "검사 실행 중",
    reviewing: "리뷰 중",
    landing: "병합 중",
    waiting_ci: "CI 대기 중",
    repairing: "문제 고치는 중",
    needs_owner: "확인 필요",
    delivered: "전달됨",
    declined: "전달 안 함",
  },
});

function modeLabel(mode: string): string {
  return mode in DELIVERY_MODE_LABELS ? DELIVERY_MODE_LABELS[mode as DeliveryMode] : DELIVERY_COPY.unknownMode;
}

export function DeliveryModes({
  modes,
  projects,
  refusal,
  save,
  pending,
  control,
  touch,
}: {
  modes: NonNullable<OrchestrationView["deliveryModes"]>;
  projects: OrchestrationView["projects"];
  refusal: Refusal | null;
  save: Save;
  pending: boolean;
  control: string;
  touch: boolean;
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
            <option value={value} disabled>{DELIVERY_COPY.unknownMode}</option>
          ) : null}
        </select>
      </label>
      {refusal?.id === projectId ? <p role="alert" className="break-words text-status-warning">{refusal.message}</p> : null}
    </div>
  );
  return (
    <Disclosure title={DELIVERY_COPY.deliveryModes} touch={touch}>
      <p className="text-muted-foreground">{DELIVERY_COPY.deliveryLater}</p>
      {row("", DELIVERY_COPY.everyProject, common, null)}
      {projects.map((project) =>
        row(
          project.projectId,
          project.name,
          project.deliveryModeSet ?? "",
          project.deliveryModeSet === null && project.deliveryMode
            ? `${DELIVERY_COPY.followCommon}: ${modeLabel(project.deliveryMode)}`
            : DELIVERY_COPY.followCommon,
        ),
      )}
      {refusal && refusal.id !== "" && !projects.some((project) => project.projectId === refusal.id) ? (
        <p role="alert" className="break-words text-status-warning">{refusal.message}</p>
      ) : null}
    </Disclosure>
  );
}

const waitsForOwner = (delivery: OrchestrationDelivery) => delivery.canAnswer || delivery.canRetry;
const isFinished = (delivery: OrchestrationDelivery) =>
  !waitsForOwner(delivery) && (delivery.state === "delivered" || delivery.state === "declined");

export function Deliveries({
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
    <section aria-label={DELIVERY_COPY.deliveries} data-testid="orchestration-deliveries" className="flex min-w-0 flex-col gap-2">
      <h3 className={HEADING}>{DELIVERY_COPY.deliveries}</h3>
      {loose ? <p role="alert" className="break-words text-status-warning">{loose}</p> : null}
      {open.length > 0 ? <ul className="flex flex-col gap-2">{open.map(entry)}</ul> : null}
      {finished.length > 0 ? (
        <Disclosure title={`${DELIVERY_COPY.deliveriesFinished} (${finished.length})`} touch={touch}>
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
        {[project, DELIVERY_STATE_LABELS[delivery.state] ?? DELIVERY_COPY.stateUnknown].filter(Boolean).join(" · ")}
      </p>
      {delivery.reason ? <p className="break-words text-muted-foreground">{delivery.reason}</p> : null}
      {where ? <p className="break-all text-muted-foreground">{where}</p> : null}
      {link ? (
        <a
          href={link}
          target="_blank"
          rel="noopener noreferrer"
          aria-label={`${DELIVERY_COPY.pullRequest} for ${delivery.title}`}
          onClick={handleExternalLinkClick}
          className={cn("self-start underline", FOCUS)}
        >
          {DELIVERY_COPY.pullRequest}
        </a>
      ) : null}
      {delivery.canAnswer ? (
        // A new question (open, then merge) starts unconfirmed.
        <DeliveryQuestion key={delivery.reason} delivery={delivery} save={save} pending={pending} button={button} />
      ) : null}
      {delivery.canRetry ? (
        <button
          type="button"
          aria-label={`${DELIVERY_COPY.retry}: ${delivery.title}`}
          disabled={pending}
          onClick={() => save({ op: "retryDelivery", goalId: delivery.goalId })}
          className={cn(button, "self-start")}
        >
          {DELIVERY_COPY.retry}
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
  const answer = (approve: boolean) => save({ op: "answerDelivery", goalId: delivery.goalId, approve });
  return (
    <TwoStepConfirm
      label={`${DELIVERY_COPY.confirmNo}: ${delivery.title}`}
      warning={DELIVERY_COPY.declineWarning}
      confirmText={DELIVERY_COPY.confirmNo}
      keepText={DELIVERY_COPY.back}
      pending={pending}
      button={button}
      onConfirm={() => answer(false)}
    >
      {(trigger) => (
        <div className="flex flex-wrap items-center gap-2">
          <button type="button" aria-label={`${DELIVERY_COPY.yes}, deliver ${delivery.title}`} disabled={pending} onClick={() => answer(true)} className={button}>
            {DELIVERY_COPY.yes}
          </button>
          <button {...trigger} type="button" aria-label={`${DELIVERY_COPY.no}, do not deliver ${delivery.title}`} disabled={pending} className={button}>
            {DELIVERY_COPY.no}
          </button>
        </div>
      )}
    </TwoStepConfirm>
  );
}
