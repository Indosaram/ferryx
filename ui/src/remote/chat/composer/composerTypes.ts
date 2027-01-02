import type React from "react";
import type { VoiceConversationProps } from "../../../components/supervisor/VoiceConversationButton";
import type { HeldMessage } from "../referenceQueue";
import type { ScheduledSendRow } from "../scheduledSendQueue";
import type {
  ReferenceComposerCapabilities,
  ReferenceComposerModelApply,
  ReferenceComposerOptionApply,
  ReferenceFileReceipt,
} from "../referenceTypes";
import type { HostSttOption } from "../useMultiDictation";
import type { ComposerSettings } from "./ComposerSettingPills";
import type {
  ChipSources,
  CitationInsert,
  ExecutionModeControl,
  PermissionControl,
  ThinkingControl,
} from "./chipTypes";

export interface MobileChatComposerHandle {
  clearDraft: () => void;
  focus: () => void;
  /** Insert a quote citation chip with an editable comment at the caret (composer.md). */
  insertCitation: (citation: CitationInsert) => void;
}

/** Where a queued follow-up goes when the send button is pressed mid-turn. */
export type FollowUpDefault = "queue" | "steer";

export interface ComposerControlChange {
  readonly controlId: string;
  readonly valueId: string;
  readonly label: string;
  readonly apply: ReferenceComposerModelApply | ReferenceComposerOptionApply;
}

/** Agents the model picker offers beside the one this chat runs on. */
export interface ComposerHarnessChoices {
  readonly others: readonly { readonly id: string; readonly label: string }[];
  /** A running chat keeps its agent, so this opens a new chat beside it. */
  readonly onOpen: (id: string) => void;
}

export interface ComposerControlNotice {
  readonly status: "applied" | "rejected" | "unknown" | "pending" | "picker";
  readonly message: string;
}

export interface ComposerContextUsage {
  /** Absent until the agent reports a model call. */
  readonly usedTokens?: number;
  /** Absent when the agent does not say how much its model holds. */
  readonly limitTokens?: number;
  /** The recorded counts of the last turn, for the ring's tooltip. */
  readonly detail?: string;
}

/**
 * The message box of the reference chat (plan task 12).
 *
 * The draft belongs to the target (owning host + backend session + daemon incarnation), so the
 * owner passes the text in and takes every edit back out; the composer keeps its own copy only
 * when it is used standalone. A file is staged on the owning host by the owner and comes back as
 * an editable mention inside the draft, never as an opaque attachment this component would have
 * to upload.
 *
 * Held rows are messages the reference chat could not deliver when the user asked; nothing here
 * sends one on its own.
 */
export interface MobileChatComposerProps {
  /** The owner-scoped draft. Absent means the composer keeps its own text. */
  readonly value?: string;
  readonly onValueChange?: (text: string) => void;
  /** The owning host refused to persist the draft; the draft is still here and the user is told. */
  readonly draftUnsaved?: boolean;
  /** Files already staged on the owning host for this target; the draft holds their mentions, the box shows tiles. */
  readonly attachments?: readonly ReferenceFileReceipt[];
  /** Stage files on the owning host and put their mentions in the draft. */
  readonly onAttachFiles?: (files: readonly File[]) => void;
  readonly showAttachments?: boolean;
  /**
   * Where a staged image's bytes can be shown. The host owns the file, so this client never
   * builds a blob URL itself: without a URL the tile falls back to the file name, like t3code.
   */
  readonly attachmentPreviewUrl?: (receipt: ReferenceFileReceipt) => string | null;
  readonly onRemoveAttachment?: (attachmentId: string) => void;
  readonly attaching?: boolean;
  readonly attachError?: string | null;
  /** Held messages for this target, in the order the user wrote them. */
  readonly heldMessages?: readonly HeldMessage[];
  /** Held rows whose send is still on its way; each stays disabled until its own answer lands. */
  readonly heldSendingIds?: readonly string[];
  readonly heldUnsaved?: boolean;
  readonly onEditHeld?: (id: string, text: string) => void;
  readonly onSendHeld?: (id: string) => void;
  readonly onRemoveHeld?: (id: string) => void;
  /**
   * Follow-ups admitted while the agent is working. Shown whenever present.
   * Cancel is only offered before delivery.
   */
  readonly queuedMessages?: readonly ScheduledSendRow[];
  readonly onCancelQueued?: (id: string) => void;
  /** Admit the draft to the target queue. `false` keeps the text in the box. */
  readonly onQueue?: (text: string) => boolean | void;
  /** Deliver now on the advertised steer path. `false` keeps the text in the box. */
  readonly onSteer?: (text: string) => boolean | void;
  /**
   * A prompt is waiting on the original pane. The card itself is drawn in the message stream by
   * the owner, never here, so the message box stays reachable with the keyboard open; this box
   * only keeps Send beside Stop while the prompt is up.
   */
  readonly promptOpen?: boolean;
  /** Something the user must know about this lane (a refused Stop, a held send, a lost host). */
  readonly warning?: string | null;
  /** One thing the user can do about the warning (retry, reconnect), drawn beside it. */
  readonly warningAction?: { readonly label: string; readonly onAction: () => void } | null;
  /** Send the draft. `false` means the owner kept it (held, refused) and the box must not clear. */
  readonly onSend: (text: string) => boolean | void;
  /** True while a turn cancel request is in flight (shows spinner on Stop button). */
  readonly stopping?: boolean;
  /**
   * Free-form voice for this conversation. Present, the composer draws a talk button beside
   * dictation and sends what was said through this same `onSend`, so a voice turn is a normal turn.
   */
  readonly voiceConversation?: VoiceConversationProps;
  readonly onStop?: () => void;
  readonly onClearDraft?: () => void;
  readonly isRunning?: boolean;
  readonly disabled?: boolean;
  readonly placeholder?: string;
  readonly className?: string;
  /** True when a mobile soft keyboard is open so the composer drops redundant bottom safe-area padding. */
  readonly keyboardOpen?: boolean;
  /**
   * Controls for this target only. Absent, null, or an empty list hides that control.
   * Nothing here is filled in from the agent name or a previous pane.
   */
  readonly composerCapabilities?: ReferenceComposerCapabilities | null;
  readonly onApplyControl?: (change: ComposerControlChange) => void;
  /** The agent this chat runs on; names the harness in the model picker. */
  readonly agentType?: string | null;
  /** Absent, the picker shows this chat's own agent only. */
  readonly harnessChoices?: ComposerHarnessChoices;
  readonly controlNotice?: ComposerControlNotice | null;
  /** A change discards dictation and drops a late result. Absent is one unnamed fence. */
  readonly dictationFence?: string;
  /** Terminal mode, or any other surface that must not keep the microphone open. */
  readonly dictationSuspended?: boolean;
  /** Prompts already sent in this thread, oldest first, for ArrowUp recall. */
  readonly sentPrompts?: readonly string[];
  /** Inline chip sources for @ files/threads/models, # pull requests and $ skills. */
  readonly chipSources?: ChipSources;
  /** Permission mode control; absent hides it. mod+shift+a cycles the modes. */
  readonly permissionControl?: PermissionControl;
  /** Execution mode (Plan / Act / Auto / Accept-Edits); absent hides it. */
  readonly executionModeControl?: ExecutionModeControl;
  /** Thinking level (off..max); absent hides it. */
  readonly thinkingControl?: ThinkingControl;
  /** Which action the send button takes mid-turn; mod+enter does the opposite. */
  readonly followUpDefault?: FollowUpDefault;
  /** Save a queued message in place after an in-composer edit. */
  readonly onEditQueued?: (id: string, text: string) => void;
  /** Remove one queued message. */
  readonly onRemoveQueued?: (id: string) => void;
  /** Send a queued message now, into the running turn when there is one. */
  readonly onSendQueuedNow?: (id: string) => void;
  /** Send an unconfirmed message again, on the person's say-so. */
  readonly onRetryQueued?: (id: string) => void;
  /** Interrupt the active turn and run this queued message immediately. */
  readonly onInterruptQueued?: (id: string) => void;
  /** Stop the running turn from the composer when the draft is empty. */
  readonly onInterrupt?: () => void;
  /** Host-side transcription on the paired computer; used when the person turned it on. */
  readonly hostStt?: HostSttOption | null;
  /** Compact harness/model trigger rendered beside mic/send inside the composer pill. */
  /** How full the model's context is; null while nothing is known about it. */
  readonly contextUsage?: ComposerContextUsage | null;
  /** Drawn under the card, attached to it. */
  readonly tray?: React.ReactNode;
  readonly harnessTrigger?: React.ReactNode;
  /** Set by an owner that knows its own choices; they replace those read from the agent. */
  readonly settings?: ComposerSettings;
  /** Optional header rendered inside the composer card above the textarea (e.g. staged image chips). */
  readonly cardHeader?: React.ReactNode;
  /** Optional status notice rendered inside the composer card below the textarea. */
  readonly cardNotice?: React.ReactNode;
  /** Optional popover/overlay anchored to the composer card container. */
  readonly cardOverlay?: React.ReactNode;
  /** Extra disabled guard for the attach button without disabling the whole composer. */
  readonly attachDisabled?: boolean;
  /** Custom tooltip/label for the attach button. */
  readonly attachTitle?: string;
  /** Optional file `accept` filter for the hidden file input (e.g. `"image/*"`). */
  readonly attachAccept?: string;
  /** Disable only submission while keeping the draft editable. */
  readonly submitDisabled?: boolean;
  /** Show a loading spinner in the primary submit slot while a send is in flight. */
  readonly submitting?: boolean;
  /** Override test ids when a host surface keeps an existing DOM contract. */
  readonly inputTestId?: string;
  readonly sendTestId?: string;
  readonly stopTestId?: string;
  readonly attachTestId?: string;
  readonly fileInputTestId?: string;
}

