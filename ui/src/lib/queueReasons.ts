/**
 * Why a queued message waits, in words. One table for the chat's queue row and the supervisor
 * panel's delivery pill, so every reason the daemon can name has one wording on every surface.
 */
import { resolveMailLanguage, type MailLanguage } from "../mail/app/i18n/language";
import queueReasonWords from "./queueReasons.json";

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

/**
 * The words of every reason, and of a reason the table does not know yet (never the raw code). The
 * hub's messenger notices read the same file (`crates/ferryx-hub-supervisor/src/supervisor/wait_words.rs`),
 * so the app and the messengers say the same thing.
 */
const TABLE = queueReasonWords as {
  readonly words: Readonly<Record<MailLanguage, Readonly<Record<QueueReason, ReasonWords>>>>;
  readonly unknown: Readonly<Record<MailLanguage, ReasonWords>>;
};
const WORDS = TABLE.words;
const UNKNOWN_WORDS = TABLE.unknown;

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
