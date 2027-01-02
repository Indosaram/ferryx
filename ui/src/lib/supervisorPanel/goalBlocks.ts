// Pure presentation model for typed goal blocks: picks the first block, maps known kinds and
// releasers to localized words, and filters actions to those this client understands.
import { localized, tr } from "../../mail/app/i18n/language";
import type { GoalBlock } from "../unifiedSupervisor";

export const KNOWN_BLOCK_ACTIONS = [
  "approve",
  "answer",
  "correct",
  "retry",
  "resume",
  "resend",
  "delivered",
  "map_host",
  "cancel",
] as const;

export type KnownBlockAction = (typeof KNOWN_BLOCK_ACTIONS)[number];

const KNOWN_ACTION_SET: ReadonlySet<string> = new Set(KNOWN_BLOCK_ACTIONS);

const BLOCK_REASON_LABELS = localized<Record<string, string>>({
  en: {
    owner_pause: "you paused it",
    ceiling_pause: "a usage ceiling paused it",
    unknown_send: "the last instruction may not have arrived",
    owner_decision: "it needs your decision",
    worker_question: "the worker asked a question",
    limit_reached: "it reached its limit",
    grant_missing: "it has no permission to continue",
    run_failed: "the last run failed",
    setup_missing: "the worker could not be set up",
    host_unreachable: "the host is unreachable",
    child_goal: "it depends on another goal",
    external_event: "it depends on an external event",
    capacity: "it cannot start yet",
    checker_unavailable: "the checker is unavailable",
    objection_window: "the completion can still be objected to",
  },
  ko: {
    owner_pause: "사용자가 일시 중지함",
    ceiling_pause: "사용 상한에 걸려 일시 중지됨",
    unknown_send: "마지막 지시가 전달됐는지 알 수 없음",
    owner_decision: "사용자의 결정이 필요함",
    worker_question: "워커가 질문함",
    limit_reached: "정해진 한도에 도달함",
    grant_missing: "계속할 권한이 없음",
    run_failed: "마지막 실행이 실패함",
    setup_missing: "워커를 준비하지 못함",
    host_unreachable: "호스트에 연결되지 않음",
    child_goal: "다른 작업이 먼저 끝나야 함",
    external_event: "외부 이벤트를 기다림",
    capacity: "아직 시작할 수 없음",
    checker_unavailable: "검사기를 쓸 수 없음",
    objection_window: "완료에 대한 이의 제기 기간임",
  },
});

const RELEASER_LABELS = localized<Record<string, string>>({
  en: {
    owner: "you",
    host: "the host",
    dependency: "another goal or event",
    capacity: "capacity",
    clock: "time to pass",
  },
  ko: {
    owner: "사용자",
    host: "호스트",
    dependency: "다른 작업이나 이벤트",
    capacity: "작업 여력",
    clock: "시간 경과",
  },
});

export const BLOCK_ACTION_LABELS = localized<Record<KnownBlockAction, string>>({
  en: {
    approve: "Approve",
    answer: "Answer",
    correct: "Correct",
    retry: "Retry",
    resume: "Resume",
    resend: "Resend",
    delivered: "Mark delivered",
    map_host: "Map host",
    cancel: "Cancel",
  },
  ko: {
    approve: "승인",
    answer: "답변",
    correct: "수정",
    retry: "다시 시도",
    resume: "재개",
    resend: "다시 보내기",
    delivered: "전달됨으로 표시",
    map_host: "호스트 연결",
    cancel: "취소",
  },
});

export type GoalBlockSummary = {
  readonly kind: string;
  readonly releaser: string;
  readonly reason: string;
  readonly waitingFor: string;
  readonly line: string;
  readonly actions: readonly KnownBlockAction[];
  readonly sinceMs: number;
  readonly limitMs?: number;
  readonly detail?: string;
};

function isKnownAction(value: string): value is KnownBlockAction {
  return KNOWN_ACTION_SET.has(value);
}

function releaserWords(releaser: string): string {
  return RELEASER_LABELS[releaser] ?? releaser.replace(/_/g, " ");
}

/** The owner's `answer <code>` for the command question a block's detail names, if it names one. */
export function questionCode(detail: string | undefined): string | null {
  return /\bcommand:([0-9a-f]{6})/.exec(detail ?? "")?.[1] ?? null;
}

/** A block's detail without the typed codes in front of it; a detail that is only codes stays. */
export function plainDetail(detail: string | undefined): string | undefined {
  return detail?.replace(/^(?:[A-Z][A-Z0-9_]+:\s*|command:[0-9a-f]+:\s*)+(?=\S)/, "");
}

/**
 * Picks the first block and formats it for display. Returns null when `blocks` is missing, empty,
 * or starts with an unknown block kind so callers fall back to today's text.
 */
export function describeGoalBlock(blocks: readonly GoalBlock[] | null | undefined): GoalBlockSummary | null {
  const first = blocks?.[0];
  if (!first) return null;
  const reason = BLOCK_REASON_LABELS[first.kind];
  if (!reason) return null;
  const waitingFor = releaserWords(first.releaser);
  const actions: KnownBlockAction[] = [];
  for (const action of first.actions) {
    if (isKnownAction(action) && !actions.includes(action)) actions.push(action);
  }
  const line = tr(
    `stopped because ${reason}, waiting for ${waitingFor}`,
    `멈춤: ${reason} (${waitingFor} 대기 중)`,
  );
  return {
    kind: first.kind,
    releaser: first.releaser,
    reason,
    waitingFor,
    line,
    actions,
    sinceMs: first.sinceMs,
    ...(first.limitMs !== undefined ? { limitMs: first.limitMs } : {}),
    ...(first.detail !== undefined ? { detail: first.detail } : {}),
  };
}
