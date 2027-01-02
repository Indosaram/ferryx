// What the two halves of a chat give each other: the transcript (this folder) reads, and the message
// box with its controls (../composer, ../controls) writes. Neither imports anything else of the other.
import type { ComponentType, Ref } from "react";

import type { Link } from "../../../connection/link";
import type { ComposerCapabilities, ReferenceTargetRef } from "./shared";

/** The session of the chat as its computer lists it. A `SessionEntry` of the worktrees feature fits. */
export interface ChatSession {
  readonly sessionId: string;
  readonly agentType?: string | null;
  readonly daemonEpoch?: string | null;
  readonly activityState?: string | null;
  /** The conversation the agent writes, where the computer knows it. */
  readonly providerSession?: unknown;
}

/** One open chat: what a request or a stored draft is bound to. */
export interface ChatLane {
  /** `Machine.key` of the computer. */
  readonly machine: string;
  readonly session: ChatSession;
  readonly link: Link;
  /**
   * What every reference-chat request names. Null until the computer said who it is; nothing is
   * sent without it. After a restart of the computer's daemon it is another one.
   */
  readonly target: ReferenceTargetRef | null;
  /** The `capabilities` of that computer. */
  readonly capabilities: readonly string[];
  /** Every text frame of the computer's `/api/v1/events`, until the returned function is called. */
  onFrame(listener: (frame: string) => void): () => void;
  /** The computer refused the target as expired: asks it who it is again. */
  refreshTarget(): void;
}

/** What the transcript knows and the message box shows or offers. */
export interface TranscriptFacts {
  /** Nothing was said yet. */
  readonly empty: boolean;
  /** The agent works, or waits for an answer. */
  readonly running: boolean;
  /** As the newest page says; null hides every control. */
  readonly composer: ComposerCapabilities | null;
  /** What the newest answer's last model call held, for the context ring. */
  readonly contextTokens: number | null;
  /** What the person sent before, oldest first and each once, for recall. */
  readonly sentPrompts: readonly string[];
}

/** A message on its way. It is drawn as the person's own until the transcript shows the real one. */
export interface OutgoingMessage {
  /** The id of its request. */
  readonly id: string;
  readonly text: string;
  readonly at: number;
}

export interface TranscriptHandle {
  /** Draws `message` at the end and goes there. */
  showOutgoing(message: OutgoingMessage): void;
  /** It was not sent, or is held: its text is in the message box again. */
  withdrawOutgoing(id: string): void;
  /** Reads the newest page now, for example after an unknown result of a send. */
  refresh(): void;
  scrollToEnd(): void;
}

/** A part of an answer to quote. `text` is plain text without quote marks. */
export interface Quote {
  readonly messageId: string;
  readonly text: string;
}

export interface ComposerHandle {
  /** Puts the quote where the person types, and the cursor after it. */
  quote(quote: Quote): void;
  /** Puts a suggested prompt into the empty message box. */
  suggest(text: string): void;
  /** Sends `text` as if it was typed, and leaves what is in the message box alone. */
  send(text: string): void;
}

export interface ComposerProps {
  readonly lane: ChatLane;
  readonly facts: TranscriptFacts;
  readonly transcript: TranscriptHandle;
  readonly ref?: Ref<ComposerHandle>;
}

/** The message box and everything docked to it. The chat screen puts it under the transcript and above the keyboard. */
export type ChatComposer = ComponentType<ComposerProps>;

export type { ComposerCapabilities, ComposerModelChoice, ComposerOption, ReferenceTargetRef } from "./shared";
