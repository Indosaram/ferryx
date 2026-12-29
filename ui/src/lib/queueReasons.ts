/**
 * Why a queued message waits, in words. One table for the chat's queue row and the supervisor
 * panel's delivery pill, so every reason the daemon can name has one wording on every surface.
 */
import { resolveMailLanguage, type MailLanguage } from "../mail/app/i18n/language";

/**
 * Every `QueueReason::wire` value (`crates/ferryx-agent-control/src/send_queue.rs`). A reason the
 * daemon adds there fails `queueReasons.test.ts` until it is listed here with its words.
 */
export const QUEUE_REASONS = [
  "AGENT_BUSY",
  "HUMAN_DRAFT_PRESENT",
  "HUMAN_DRAFT_UNKNOWN",
  "SCHEDULED_TIME",
  "AWAITING_NEXT_WAKE",
  "OFFLINE_OR_THROTTLED",
  "PROMPT_OPEN",
  "CONVERSATION_CHANGED",
  "NO_AGENT",
  "AGENT_BOOTING",
  "PANE_SUSPENDED",
  "SCREEN_UNRECOGNIZED",
] as const;

export type QueueReason = (typeof QUEUE_REASONS)[number];

interface ReasonWords {
  /** The short reason inside the panel's `queued(...)` pill. */
  readonly pill: string;
  /**
   * The chat queue row's label when a finished turn alone will not send the message, or null
   * when the row's plain "Queued" already says it.
   */
  readonly hold: string | null;
}

const WORDS: Readonly<Record<MailLanguage, Readonly<Record<QueueReason, ReasonWords>>>> = {
  en: {
    AGENT_BUSY: { pill: "agent busy", hold: null },
    HUMAN_DRAFT_PRESENT: { pill: "draft held", hold: "Waiting for the text typed in the pane" },
    HUMAN_DRAFT_UNKNOWN: { pill: "draft held", hold: "Waiting for the text typed in the pane" },
    SCHEDULED_TIME: { pill: "scheduled", hold: "Scheduled" },
    AWAITING_NEXT_WAKE: { pill: "next wake", hold: "Waiting for the next wake" },
    OFFLINE_OR_THROTTLED: { pill: "offline", hold: "Waiting for the computer" },
    PROMPT_OPEN: { pill: "prompt open", hold: "Waiting for a prompt" },
    CONVERSATION_CHANGED: { pill: "conversation changed", hold: "Conversation changed" },
    NO_AGENT: { pill: "no agent", hold: "No agent is running in the pane" },
    AGENT_BOOTING: { pill: "agent starting", hold: "The agent is starting" },
    PANE_SUSPENDED: { pill: "pane stopped", hold: "The pane is stopped. Resume it" },
    SCREEN_UNRECOGNIZED: {
      pill: "screen not recognised: open the pane and look",
      hold: "Screen not recognised. Open the pane and look",
    },
  },
  ko: {
    AGENT_BUSY: { pill: "에이전트 작업 중", hold: null },
    HUMAN_DRAFT_PRESENT: { pill: "작성 중인 글 있음", hold: "터미널에 작성 중인 글이 있어 기다리는 중" },
    HUMAN_DRAFT_UNKNOWN: { pill: "작성 중인 글 있음", hold: "터미널에 작성 중인 글이 있어 기다리는 중" },
    SCHEDULED_TIME: { pill: "예약됨", hold: "예약됨" },
    AWAITING_NEXT_WAKE: { pill: "다음 확인 대기", hold: "다음 확인 시각까지 기다리는 중" },
    OFFLINE_OR_THROTTLED: { pill: "오프라인", hold: "컴퓨터 연결을 기다리는 중" },
    PROMPT_OPEN: { pill: "질문 대기", hold: "질문에 먼저 답해야 보냅니다" },
    CONVERSATION_CHANGED: { pill: "대화 변경됨", hold: "대화가 바뀌었습니다" },
    NO_AGENT: { pill: "에이전트 없음", hold: "터미널에 실행 중인 에이전트가 없습니다" },
    AGENT_BOOTING: { pill: "에이전트 시작 중", hold: "에이전트 시작을 기다리는 중" },
    PANE_SUSPENDED: { pill: "터미널 멈춤", hold: "터미널이 멈춰 있습니다. 다시 실행하세요" },
    SCREEN_UNRECOGNIZED: {
      pill: "화면 인식 안 됨: 터미널을 열어 확인하세요",
      hold: "화면을 인식하지 못했습니다. 터미널을 열어 확인하세요",
    },
  },
};

/** What a reason the table does not know yet says: never the raw code. */
const UNKNOWN_WORDS: Readonly<Record<MailLanguage, ReasonWords>> = {
  en: { pill: "waiting", hold: "Waiting, not sent yet" },
  ko: { pill: "대기 중", hold: "아직 보내지 않고 기다리는 중" },
};

export function isQueueReason(code: string): code is QueueReason {
  return (QUEUE_REASONS as readonly string[]).includes(code);
}

function wordsOf(code: string, language: MailLanguage): ReasonWords {
  return isQueueReason(code) ? WORDS[language][code] : UNKNOWN_WORDS[language];
}

/** The short reason of the panel's delivery pill; an unknown code reads as a plain wait. */
export function queueReasonPill(code: string, language: MailLanguage = resolveMailLanguage()): string {
  return wordsOf(code, language).pill;
}

/**
 * The chat queue row's label for a waiting message, or null when the plain "Queued" says it.
 * An unknown code gets a general sentence, never the code itself.
 */
export function queueReasonHold(code: string | null | undefined, language: MailLanguage = resolveMailLanguage()): string | null {
  if (!code) return null;
  return wordsOf(code, language).hold;
}
