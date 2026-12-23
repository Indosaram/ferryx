import type React from "react";
import type { DesktopChatSendChoice } from "../../../lib/desktopChat";
import type { SendMode } from "../../../lib/scopedContracts";
import type { AttachmentRef } from "../../../lib/supervisorChatTypes";
import type { VoiceConversationProps } from "../../../components/supervisor/VoiceConversationButton";
import type { HeldMessage } from "../referenceQueue";
import type { FollowUpMessage } from "../referenceFollowUp";
import type {
  ReferenceComposerCapabilities,
  ReferenceComposerModelApply,
  ReferenceComposerOptionApply,
  ReferenceFileReceipt,
} from "../referenceTypes";
import type { DictationSubmit, HostSttOption } from "../useMultiDictation";
import type { VoiceTargetSession } from "../MultiTargetVoiceSheet";
import type {
  AdditionalDirsControl,
  AgentControl,
  ChipSources,
  CitationInsert,
  ExecutionModeControl,
  FastModeControl,
  PermissionControl,
  QueueModeControl,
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

/** Dictate once and send to several sessions; absent hides the multi-target button. */
export interface ComposerMultiTargetVoice {
  readonly sessions: readonly VoiceTargetSession[];
  /** The session this composer belongs to, pre-selected in the picker. */
  readonly currentSessionId?: string | null;
  readonly submit: DictationSubmit;
}

export interface ComposerControlChange {
  readonly controlId: string;
  readonly valueId: string;
  readonly label: string;
  readonly apply: ReferenceComposerModelApply | ReferenceComposerOptionApply;
}

export interface ComposerControlNotice {
  readonly status: "applied" | "rejected" | "unknown" | "pending" | "picker";
  readonly message: string;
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
  /** Files already staged on the owning host for this target; the draft holds their mentions. */
  readonly attachments?: readonly ReferenceFileReceipt[];
  /** Stage files on the owning host; caret is where the mention is inserted. */
  readonly onAttachFiles?: (files: readonly File[], caret: number) => void;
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
  readonly queuedMessages?: readonly FollowUpMessage[];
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
  readonly onSend: (text: string, stagedAttachments?: readonly AttachmentRef[]) => boolean | void;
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
  /** The repository and branch strip drawn under the message box. */
  readonly footer?: React.ReactNode;
  /**
   * Controls for this target only. Absent, null, or an empty list hides that control.
   * Nothing here is filled in from the agent name or a previous pane.
   */
  readonly composerCapabilities?: ReferenceComposerCapabilities | null;
  readonly onApplyControl?: (change: ComposerControlChange) => void;
  readonly controlNotice?: ComposerControlNotice | null;
  /** A change discards dictation and drops a late result. Absent is one unnamed fence. */
  readonly dictationFence?: string;
  /** Terminal mode, or any other surface that must not keep the microphone open. */
  readonly dictationSuspended?: boolean;
  /** Prompts already sent in this thread, oldest first, for ArrowUp recall. */
  readonly sentPrompts?: readonly string[];
  /** Inline chip sources for @ threads/models, # pull requests and $ skills. */
  readonly chipSources?: ChipSources;
  /** Permission mode control; absent hides it. mod+shift+a cycles the modes. */
  readonly permissionControl?: PermissionControl;
  /** Execution mode (Plan / Act / Auto / Accept-Edits); absent hides it. */
  readonly executionModeControl?: ExecutionModeControl;
  /** Custom `--agent` selector; absent hides it. */
  readonly agentControl?: AgentControl;
  /** Thinking level (off..max); absent hides it. */
  readonly thinkingControl?: ThinkingControl;
  /** Fast mode toggle; absent hides it. */
  readonly fastModeControl?: FastModeControl;
  /** `--add-dir` pills; absent hides it. */
  readonly additionalDirsControl?: AdditionalDirsControl;
  /** Steering / follow-up delivery mode; absent hides it. */
  readonly queueModeControl?: QueueModeControl;
  /** Which action the send button takes mid-turn; mod+enter does the opposite. */
  readonly followUpDefault?: FollowUpDefault;
  /** Save a queued message in place after an in-composer edit. */
  readonly onEditQueued?: (id: string, text: string) => void;
  /** Remove one queued message. */
  readonly onRemoveQueued?: (id: string) => void;
  /** Send a queued message now, into the running turn when there is one. */
  readonly onSendQueuedNow?: (id: string) => void;
  /** Interrupt the active turn and run this queued message immediately. */
  readonly onInterruptQueued?: (id: string) => void;
  /** Stop the running turn from the composer when the draft is empty. */
  readonly onInterrupt?: () => void;
  /**
   * Scheduled send (Interrupt now, After this turn, Next wake, In N min). Present, the send button
   * gains an options menu, also opened by a long press. `false` keeps the text in the box.
   */
  readonly onScheduledSend?: (text: string, mode: SendMode, choice: DesktopChatSendChoice) => boolean | void;
  /** The N of "In N min"; defaults to 10. */
  readonly scheduledSendMinutes?: number;
  /** Host-side transcription on the paired computer; used when the person turned it on. */
  readonly hostStt?: HostSttOption | null;
  readonly multiTargetVoice?: ComposerMultiTargetVoice;
  /** Shows the dictionary hints button next to the microphone. */
  readonly showDictionaryHints?: boolean;
  /** Compact harness/model trigger rendered beside mic/send inside the composer pill. */
  readonly harnessTrigger?: React.ReactNode;
  /** Extra controls placed on the left side of the toolbar, right beside the attach button. */
  readonly leftControls?: React.ReactNode;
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
  /** Optional primary control rendered in place of Send while the draft is empty (e.g. Live voice). */
  readonly emptyPrimaryAction?: React.ReactNode;
  /** Override test ids when a host surface keeps an existing DOM contract. */
  readonly inputTestId?: string;
  readonly sendTestId?: string;
  readonly stopTestId?: string;
  readonly attachTestId?: string;
  readonly fileInputTestId?: string;
}

