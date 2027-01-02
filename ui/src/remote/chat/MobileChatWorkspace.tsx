import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ChatStartTray } from "./ChatStartTray";
import { useVirtualizer } from "@tanstack/react-virtual";
import { ChevronDown, ChevronLeft, GitBranch, GitPullRequest } from "lucide-react";
import { cn } from "../../lib/cn";
import { handleExternalLinkClick, safeExternalUrl } from "../../lib/externalLinks";
import {
  ActivityIndicator,
  ActivityState,
  ReferenceAbandonedBranchDisclosure,
  ReferenceDisclosureBanner,
  ReferenceOlderPageControl,
  ReferenceOlderState,
  ReferencePartRenderContext,
} from "./MobileChatComponents";
import { MobileChatMessage, MobileChatMessageProps } from "./MobileChatMessage";
import { MobileChatComposer, MobileChatComposerHandle } from "./MobileChatComposer";
import { DockedDecisionShelf, type DecisionShelfItem } from "./DockedDecisionShelf";
import { chatDensityClasses, useChatDensity } from "./ChatDensityContext";
import { latestReferenceTokenUsage } from "./referenceWorkGroup";
import type { VoiceConversationProps } from "../../components/supervisor/VoiceConversationButton";
import type { ComposerControlChange, ComposerControlNotice } from "./MobileChatComposer";
import type { ComposerSettings } from "./composer/ComposerSettingPills";
import type { ComposerHarnessChoices } from "./composer/composerTypes";
import type { HeldMessage } from "./referenceQueue";
import type { ScheduledSendRow } from "./scheduledSendQueue";
import type {
  ReferenceAbandonedBranch,
  ReferenceContinueMode,
  ReferenceComposerCapabilities,
  ReferenceFileReceipt,
} from "./referenceTypes";
import type {
  ChipSources,
  CitationInsert,
  ExecutionModeControl,
  PermissionControl,
  PermissionMode,
  ThinkingControl,
} from "./composer/chipTypes";
import { citeIntoComposer, composerSeams, messageSeams } from "./workspace/seams";
import {
  ThreadFindBar,
  ThreadFindProvider,
  useThreadFind,
  useThreadFindHotkey,
} from "./messages/threadFind";
import type { AnnounceLevel } from "./messages/announcer";
import { usePaneActivityClaim, type PaneActivityClaim } from "./workspace/paneActivity";
import { TimelineMinimap } from "./workspace/TimelineMinimap";
import { ThreadVisitWatermark } from "./workspace/ThreadVisitWatermark";
import {
  advanceVisit,
  EMPTY_VISIT,
  type ThreadVisitState,
} from "./workspace/timelineWatermark";
import type { HostSttOption } from "./useMultiDictation";
import {
  deriveTimelineMinimapItems,
  resolveTimelineMinimapIndexBinarySearch,
} from "./workspace/timelineMinimapItems";
import {
  animatePageScroll,
  timelinePageScrollKey,
  type PageScrollKey,
} from "./workspace/pageScroll";
import {
  anchoredScrollTop,
  EMPTY_VIEWPORT,
  FOLLOW_THRESHOLD_PX,
  snapshotViewport,
  type TimelineViewportSnapshot,
} from "./workspace/timelineScrollAnchoring";
import { CHAT_COPY } from "./chatCopy";
import { tr } from "../../mail/app/i18n/language";
export { FOLLOW_THRESHOLD_PX } from "./workspace/timelineScrollAnchoring";

/** Virtualize message rows once a thread exceeds this length and has a measured scroll viewport. */
export const CHAT_VIRTUALIZE_THRESHOLD = 40;
const CHAT_VIRTUAL_ESTIMATED_ROW_PX = 112;
const CHAT_VIRTUAL_ROW_GAP_PX = 14;
const CHAT_VIRTUAL_OVERSCAN = 8;

function resolveMinimapIndexFromMessageIndex(
  userMessageIndices: readonly number[],
  targetMessageIndex: number,
): number | null {
  if (userMessageIndices.length === 0) return null;
  let lo = 0;
  let hi = userMessageIndices.length - 1;
  let result: number | null = null;
  while (lo <= hi) {
    const mid = (lo + hi) >>> 1;
    const msgIdx = userMessageIndices[mid]!;
    if (msgIdx <= targetMessageIndex) {
      result = mid;
      lo = mid + 1;
    } else {
      hi = mid - 1;
    }
  }
  return result;
}

/**
 * The chat lens over the original pane (plan task 12).
 *
 * One thing is deliberately absent: this component never mounts a terminal. The chat is the
 * default at every width and the terminal is an explicit mode the owner switches to, so a
 * nested drawer here would be a second owner of the same session and a second place for the
 * geometry to be decided. The owner's own chrome holds the one chat/terminal switch.
 *
 * Abandoned branches arrive on individual turns in the frozen DTO, but the reference discloses
 * them once for the page: they are composed here and never forwarded to a turn.
 */
export interface MobileChatWorkspaceProps {
  /** A stored transcript that is only read: no composer, decisions or continuation under it. */
  readonly readOnlyTranscript?: boolean;
  readonly messages: readonly MobileChatMessageProps[];
  /** `false` means the owner kept the draft (held, refused); the box must not clear it. */
  readonly onSendMessage: (text: string) => boolean | void;
  readonly voiceConversation?: VoiceConversationProps;
  readonly onStopExecution?: () => void;
  /** Interrupt the running turn (t3code composer.md:269 — shown when running with an empty draft). */
  readonly onInterrupt?: () => void;
  readonly isRunning?: boolean;
  readonly activityState?: ActivityState;
  readonly activityLabel?: string;
  readonly workspaceLabel?: string;
  readonly worktreeLabel?: string;
  /** The computer the agent runs on; named under the box while the chat is empty. */
  readonly hostLabel?: string;
  readonly onOpenWorkspaces?: () => void;
  readonly onOpenTerminal?: () => void;
  /** The agent detected in the pane (registry id); null or absent for a plain shell. */
  readonly agentType?: string | null;

  /**
   * Available continuation modes for a new pane on the same host. The owner decides availability.
   * This component only forwards the press; it does not stop the source or retry an unknown create.
   */
  readonly continuationModes?: readonly ReferenceContinueMode[];
  readonly onContinueInNewPane?: (mode: ReferenceContinueMode) => void;
  readonly continuationHeld?: boolean;
  /**
   * Full affordance for this pane. Unavailable modes stay visible as typed reasons.
   * Absent falls back to `continuationModes` and shows no reasons.
   */
  readonly continuationOffers?: readonly {
    readonly mode: ReferenceContinueMode;
    readonly available: boolean;
    readonly reason: string | null;
  }[];

  /** The disclosure for this page source; null when the page is native. */
  readonly pageDisclosure?: string | null;
  /** Abandoned branches for the page: composed once here, never per turn. */
  readonly pageAbandoned?: ReferenceAbandonedBranch | null;
  readonly hasOlderPage?: boolean;
  readonly loadedOlder?: boolean;
  readonly olderState?: ReferenceOlderState;
  readonly onLoadOlder?: () => void;

  /** The owner-scoped draft, and the files the owner already staged for this target. */
  readonly draft?: string;
  readonly onDraftChange?: (text: string) => void;
  readonly draftUnsaved?: boolean;
  readonly stagedFiles?: readonly ReferenceFileReceipt[];
  readonly onAttachFiles?: (files: readonly File[]) => void;
  readonly showAttachments?: boolean;
  readonly onRemoveStagedFile?: (attachmentId: string) => void;
  readonly attaching?: boolean;
  readonly attachError?: string | null;

  /** Held messages for this target; only an explicit press sends one. */
  readonly heldMessages?: readonly HeldMessage[];
  /** Held rows whose send is still on its way: each stays disabled until its own answer lands. */
  readonly heldSendingIds?: readonly string[];
  readonly heldUnsaved?: boolean;
  readonly onEditHeld?: (id: string, text: string) => void;
  readonly onSendHeld?: (id: string) => void;
  readonly onRemoveHeld?: (id: string) => void;
  /** Follow-ups waiting for the turn to end. The owner admits, cancels, and delivers them. */
  readonly queuedMessages?: readonly ScheduledSendRow[];
  readonly onCancelQueued?: (id: string) => void;
  readonly onQueueMessage?: (text: string) => boolean | void;
  readonly onSteerMessage?: (text: string) => boolean | void;

  /**
   * A prompt waiting on the original pane. It is docked in the decision shelf directly above the
   * message box, with any `decisionCards`, so every pending decision has one place on screen.
   */
  readonly promptCard?: React.ReactNode;
  /** Other pending decisions for this lane (auxiliary approval or prompt cards). */
  readonly decisionCards?: readonly DecisionShelfItem[];
  /** The owner's handle on the message box, so an answered prompt can pass the focus on to it. */
  readonly composerHandleRef?: React.MutableRefObject<MobileChatComposerHandle | null>;
  /** Something the user must know about this lane. */
  readonly composerWarning?: string | null;
  /** One action for the composer warning (retry, reconnect), drawn as a 44px button beside it. */
  readonly composerWarningAction?: { readonly label: string; readonly onAction: () => void } | null;
  /** Where a part bytes live when the page does not carry them. */
  readonly referenceContext?: ReferencePartRenderContext;

  readonly className?: string;
  readonly warnings?: readonly string[];
  readonly composerPlaceholder?: string;
  readonly harnessTrigger?: React.ReactNode;
  /** Mobile: hide the centered empty-state hero & subtitle for a clean blank chat canvas. */
  readonly minimalEmptyState?: boolean;
  readonly disabled?: boolean;
  readonly composerCapabilities?: ReferenceComposerCapabilities | null;
  readonly harnessChoices?: ComposerHarnessChoices;
  readonly onApplyControl?: (change: ComposerControlChange) => void;
  readonly controlNotice?: ComposerControlNotice | null;
  readonly dictationFence?: string;
  readonly dictationSuspended?: boolean;

  readonly headerTitle?: string;
  readonly headerSubtitle?: string;
  readonly headerBranch?: string | null;
  readonly headerPr?: {
    readonly number: number;
    readonly label?: string;
    readonly url?: string | null;
    readonly state?: string;
  } | null;
  readonly showHeader?: boolean;
  readonly onBack?: () => void;
  readonly headerActions?: React.ReactNode;
  /** Optional host-side speech-to-text backend for composer dictation fallback. */
  readonly hostStt?: HostSttOption | null;
  /** True when a mobile soft keyboard is open so the composer drops redundant bottom safe-area padding. */
  readonly keyboardOpen?: boolean;
  /** Incrementing signal to open the in-thread Find bar from a touch/toolbar trigger. */
  readonly findOpenRequest?: number;

  // --- Frozen chat-parity seams (plan chat-t3-parity-20261125, shared interfaces) ---
  /**
   * INTEGRATION NOTE (lane G5): the props below are the workspace's half of the frozen
   * composer/message contracts. G3 (composer) and G4 (messages) add the rendering halves in
   * parallel; until those land, this component accepts them so callers can wire today, and
   * the rendering is a documented no-op — none of these fake behaviour on their own.
   *
   * - `chipSources`, `permissionControl`: rendered by the composer lane (composer/chipTypes.ts).
   * - `sentPrompts`, `onEditQueued`, `onRemoveQueued`, `onSendQueuedNow`, `onInterruptQueued`:
   *   consumed by the composer's prompt history and queued-row actions once G3 adds them.
   * - `onCiteSelection`: emitted by the transcript (G4); the owner wires it to
   *   `composerHandleRef.current.insertCitation` (`MobileChatComposerHandle` grows it in G3).
   * - `onOpenFile` / `onOpenExternal`: consumed by file links and external links in the
   *   message renderer (G4).
   * - `toolCallVisibility`, `announceLevel`, `onSaveImage`, `onCopyImage`: consumed by the
   *   message renderer (G4), which owns the filter and the announcement copy. The mode is
   *   forwarded, not applied here: only the renderer knows the find-bar override and which of
   *   a turn's parts zen keeps.
   */
  readonly chipSources?: ChipSources;
  readonly permissionControl?: PermissionControl;
  readonly executionModeControl?: ExecutionModeControl;
  readonly thinkingControl?: ThinkingControl;
  readonly sentPrompts?: readonly string[];
  readonly onEditQueued?: (id: string, text: string) => void;
  readonly onRemoveQueued?: (id: string) => void;
  readonly onSendQueuedNow?: (id: string) => void;
  readonly onRetryQueued?: (id: string) => void;
  readonly onInterruptQueued?: (id: string) => void;
  readonly onCiteSelection?: (citation: CitationInsert) => void;
  readonly toolCallVisibility?: ToolCallVisibility;
  readonly announceLevel?: AnnounceLevel;
  readonly onSaveImage?: (src: string, name?: string) => void;
  readonly onCopyImage?: (src: string) => void;
  readonly onOpenFile?: (path: string, line?: number) => void;
  readonly onOpenExternal?: (url: string, meta?: { readonly shiftKey?: boolean; readonly modifierKey?: boolean }) => void;
  /**
   * Whether this pane is the one the user is looking at. A hidden pane (a background tab) is not,
   * and neither is the other leaf of a split until the user points at it. Window-scoped shortcuts
   * (Find) answer only from the active pane; absent means this pane is the only one.
   */
  readonly active?: boolean;
  /** Extra controls for this lane, drawn directly above the message box (e.g. supervisor model/status toolbar). */
  readonly composerToolbar?: React.ReactNode;
  /** Optional primary actions (e.g. start Claude/Codex) rendered directly inside the centered empty state. */
  readonly emptyStateActions?: React.ReactNode;
  /** Optional banner rendered directly below the header (e.g. supervisor pause/read-only/error notices). */
  readonly banner?: React.ReactNode;
  /** Custom empty state rendered in place of the default hero when there are no messages. */
  readonly emptyState?: React.ReactNode;
  /** Optional content rendered at the start of the message stream, above messages. */
  readonly streamHeader?: React.ReactNode;
  /** Optional content rendered at the end of the message stream (e.g. outbox failures, folded children). */
  readonly streamFooter?: React.ReactNode;
  /** Optional test id override for the scrollable message stream container. */
  readonly streamTestId?: string;
  /** Optional ARIA role and label for the message stream container (e.g. role="log", aria-label={tr("Turn feed", "대화 내용")}). */
  readonly streamRole?: React.AriaRole;
  readonly streamAriaLabel?: string;
  /** Optional test id / label overrides for the header back button. */
  readonly backTestId?: string;
  readonly backLabel?: string;
  readonly attachmentPreviewUrl?: (receipt: ReferenceFileReceipt) => string | null;
  readonly composerSettings?: ComposerSettings;
  readonly composerCardHeader?: React.ReactNode;
  readonly composerCardNotice?: React.ReactNode;
  readonly composerCardOverlay?: React.ReactNode;
  readonly composerAttachDisabled?: boolean;
  readonly composerAttachTitle?: string;
  readonly composerAttachAccept?: string;
  readonly composerSubmitDisabled?: boolean;
  readonly composerSubmitting?: boolean;
  readonly composerInputTestId?: string;
  readonly composerSendTestId?: string;
  readonly composerStopTestId?: string;
  readonly composerAttachTestId?: string;
  readonly composerFileInputTestId?: string;
  readonly composerStopping?: boolean;
  readonly composerOffline?: boolean;
}
export type {
  ChipSources,
  CitationInsert,
  ExecutionModeControl,
  PermissionControl,
  PermissionMode,
  ThinkingControl,
};

/**
 * How much of a turn's tool work the reader sees, mirroring t3code's pane chat preference.
 * `zen` hides the tool rows like `hide-all`; the composer chrome it also folds belongs to
 * the composer lane (G3), not here.
 */
export type ToolCallVisibility = "all" | "hide-successful" | "hide-all" | "zen";

/**
 * Drops the tool rows a visibility mode hides; thinking prose stays in every mode.
 *
 * This covers the legacy `toolCalls` path only. Those rows are `ToolCallCardProps`, whose `kind`
 * is optional and unset by the history mapper, so the message renderer's own part-level filter
 * (which keys on `kind`) cannot classify them and keeps them in every mode. A turn carrying
 * `referenceParts` is filtered by the renderer instead, which also knows the find-bar override
 * and which parts zen keeps; forwarding the mode there is what lets those rules apply.
 */
export function applyToolCallVisibility<T>(
  visibility: ToolCallVisibility,
  toolCalls: readonly T[] | undefined,
): T[] | undefined {
  if (!toolCalls || toolCalls.length === 0 || visibility === "all") {
    return toolCalls as T[] | undefined;
  }
  // Approvals, questions, and errors always show (activity-log.md). A failed call is the one
  // row every mode keeps, so it survives hide-all and zen instead of vanishing with the rest.
  const isFailed = (call: T) =>
    typeof call === "object" && call !== null && "status" in call && (call as { status?: unknown }).status === "error";
  if (visibility === "hide-all" || visibility === "zen") {
    const failed = toolCalls.filter(isFailed);
    if (failed.length === 0) return undefined;
    return failed.length === toolCalls.length ? (toolCalls as T[]) : failed;
  }
  // The status field exists only on the tool-call shape, never on thinking blocks.
  const kept = toolCalls.filter(
    (call) => isFailed(call) || !((typeof call === "object" && call !== null && "status" in call) && (call as { status?: unknown }).status === "success"),
  );
  return kept.length === toolCalls.length ? (toolCalls as T[]) : kept;
}

/**
 * The assistant messages that close their turn, for zen: the last assistant message that has prose
 * before the next user message (or the end of the transcript). A rich turn marks its own final
 * reply by part phase, and that mark always wins; this covers the legacy path, whose turns carry
 * no phases, so zen keeps an answer instead of hiding it along with the commentary around it.
 *
 * The last message alone is not the answer: an agent that ends a turn with a tool-only message
 * (a final search, a failing command) would hand the "final reply" mark to a message with no prose,
 * and zen would then hide the answer that precedes it. A turn with no prose at all falls back to
 * its last assistant message, so the mark still exists where the renderer expects one.
 */
export function finalReplyIds(messages: readonly MobileChatMessageProps[]): ReadonlySet<string> {
  const ids = new Set<string>();
  for (let index = 0; index < messages.length; index += 1) {
    if (messages[index]!.role !== "assistant") continue;
    const next = messages[index + 1];
    if (next !== undefined && next.role !== "user") continue;
    // The turn ends here: prefer the last assistant message of the run that carries prose.
    let start = index;
    while (start > 0 && messages[start - 1]!.role === "assistant") start -= 1;
    let answer: string | null = null;
    for (let cursor = start; cursor <= index; cursor += 1) {
      const candidate = messages[cursor]!;
      if (hasProsePart(candidate)) answer = candidate.id;
    }
    ids.add(answer ?? messages[index]!.id);
  }
  return ids;
}

/** Whether a turn draws prose: its text parts, or the legacy `content`. */
function hasProsePart(message: MobileChatMessageProps): boolean {
  if (message.referenceParts && message.referenceParts.length > 0) {
    return message.referenceParts.some((part) => part.kind === "text" && part.text.trim().length > 0);
  }
  return message.content.trim().length > 0;
}

function prefersReducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    window.matchMedia?.("(prefers-reduced-motion: reduce)").matches === true
  );
}

/**
 * The minimap shows only where its own media query does (fine pointer, desktop width), so
 * the per-scroll measurement that feeds it is skipped everywhere else.
 */
function minimapVisible(): boolean {
  return (
    typeof window !== "undefined" &&
    window.matchMedia?.("(pointer: fine) and (min-width: 1024px)").matches === true
  );
}

/**
 * Only the modes the reader can take are drawn. A mode the owner refused (its offer carries the
 * reason) is not something the reader can act on, so nothing about it is shown: a row of
 * "fork: ..." / "resume: ..." above the message box read as internal state, not as a control.
 */
function ContinuationStrip({
  offers,
  modes,
  held,
  onContinue,
}: {
  readonly offers?: readonly {
    readonly mode: ReferenceContinueMode;
    readonly available: boolean;
    readonly reason: string | null;
  }[];
  readonly modes?: readonly ReferenceContinueMode[];
  readonly held: boolean;
  readonly onContinue?: (mode: ReferenceContinueMode) => void;
}) {
  const dc = chatDensityClasses(useChatDensity());
  const rows = offers ?? (modes ?? []).map((mode) => ({ mode, available: true, reason: null as string | null }));
  if (!onContinue || rows.length === 0) return null;
  const available = rows.filter((row) => row.available);
  if (available.length === 0) return null;
  return (
    <div data-testid="continuation-strip" className={cn("flex flex-wrap items-center gap-2", dc.continuationStrip)}>
      {available.map((row) => {
        const label = available.length === 1 ? "Continue in new pane" : `Continue in new pane (${row.mode})`;
        return (
          <button
            key={row.mode}
            type="button"
            data-testid={`continue-in-new-pane-${row.mode}`}
            data-mode={row.mode}
            aria-label={label}
            title={label}
            disabled={held}
            onClick={() => {
              if (!held) onContinue(row.mode);
            }}
            className={cn(
              "flex shrink-0 items-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
              dc.continuationButton,
            )}
          >
            {label}
          </button>
        );
      })}
    </div>
  );
}

/**
 * Starters built from what the client already knows about the pane. A pane with no detected agent
 * (a plain shell) gets none: there is nobody to ask, and a canned prompt would be typed into a
 * shell. An agent pane gets prompts that name its worktree, so they read as about this work.
 */
export function chatStarterPrompts(
  agentType: string | null | undefined,
  worktreeLabel: string | null | undefined,
): readonly string[] {
  if (!agentType || agentType.trim().length === 0) return [];
  const where = worktreeLabel && worktreeLabel.trim().length > 0 ? ` on ${worktreeLabel.trim()}` : "";
  return [
    `Summarize where the work${where} stands`,
    `Review the uncommitted changes${where}`,
    `Run the tests${where} and fix what fails`,
  ];
}

/**
 * Turns a `/tree` walked away from, composed for the page: the reference renders this once at
 * the top of the transcript, not on every turn that carries one.
 */
function aggregateReferenceAbandoned(
  messages: readonly MobileChatMessageProps[],
): ReferenceAbandonedBranch | null {
  let count = 0;
  let branches = 0;
  let summary: string | null = null;
  for (const message of messages) {
    const branch = message.referenceAbandoned;
    if (!branch) continue;
    count += branch.count;
    branches += branch.branches;
    if (summary === null && branch.summary) summary = branch.summary;
  }
  if (count === 0 && branches === 0) return null;
  return summary === null ? { count, branches } : { count, branches, summary };
}

/**
 * Find in thread (t3code, docs/user/activity-log.md). One provider per thread: Cmd/Ctrl+F opens
 * the bar, Escape closes it, and while it is open the zen-hidden in-between turns show again.
 * The hotkey and touch-trigger bridge have to run inside the provider to see its state, so they
 * live in this child; the bar itself mounts inside the workspace's `relative` root container so
 * it stays scoped to this pane.
 */
const ThreadFindBridge: React.FC<{
  isActive: () => boolean;
  findOpenRequest?: number;
}> = ({ isActive, findOpenRequest }) => {
  const find = useThreadFind();
  useThreadFindHotkey(find, isActive);
  const lastRequestRef = useRef(0);
  useEffect(() => {
    if (findOpenRequest === undefined || findOpenRequest <= lastRequestRef.current) return;
    lastRequestRef.current = findOpenRequest;
    find?.openFind();
  }, [find, findOpenRequest]);
  return null;
};

export const MobileChatWorkspace: React.FC<MobileChatWorkspaceProps> = ({
  active = true,
  findOpenRequest,
  ...props
}) => {
  // Which mounted pane answers Find: a background tab and the unfocused leaf of a split must not.
  const paneClaim = usePaneActivityClaim(active);
  return (
    <ThreadFindProvider renderBar={false}>
      <ThreadFindBridge isActive={paneClaim.isActive} findOpenRequest={findOpenRequest} />
      <MobileChatWorkspaceBody {...props} paneClaim={paneClaim} />
    </ThreadFindProvider>
  );
};

const MobileChatWorkspaceBody: React.FC<
  MobileChatWorkspaceProps & { readonly paneClaim: PaneActivityClaim }
> = ({
  messages,
  onSendMessage,
  voiceConversation,
  onStopExecution,
  onInterrupt,
  isRunning = false,
  activityState = "idle",
  activityLabel,
  workspaceLabel,
  worktreeLabel,
  hostLabel,
  onOpenWorkspaces,
  onOpenTerminal,
  agentType = null,
  showHeader = true,
  continuationModes,
  onContinueInNewPane,
  continuationHeld = false,
  continuationOffers,
  pageDisclosure = null,
  pageAbandoned = null,
  hasOlderPage = false,
  loadedOlder = false,
  olderState = "idle",
  onLoadOlder,
  draft,
  onDraftChange,
  draftUnsaved = false,
  stagedFiles,
  onAttachFiles,
  showAttachments,
  onRemoveStagedFile,
  attaching = false,
  attachError = null,
  heldMessages,
  heldSendingIds,
  heldUnsaved = false,
  onEditHeld,
  onSendHeld,
  onRemoveHeld,
  queuedMessages,
  onCancelQueued,
  onQueueMessage,
  onSteerMessage,
  promptCard,
  decisionCards,
  composerHandleRef,
  composerWarning = null,
  composerWarningAction = null,
  referenceContext,
  className,
  warnings,
  composerPlaceholder,
  harnessTrigger,
  minimalEmptyState = false,
  disabled = false,
  readOnlyTranscript = false,
  composerCapabilities = null,
  harnessChoices,
  onApplyControl,
  controlNotice = null,
  dictationFence,
  dictationSuspended = false,
  headerTitle,
  headerSubtitle,
  headerBranch = null,
  headerPr = null,
  onBack,
  headerActions,
  hostStt = null,
  keyboardOpen = false,
  toolCallVisibility = "all",
  chipSources,
  permissionControl,
  executionModeControl,
  thinkingControl,
  sentPrompts,
  onEditQueued,
  onRemoveQueued,
  onSendQueuedNow,
  onRetryQueued,
  onInterruptQueued,
  onCiteSelection,
  onOpenFile,
  onOpenExternal,
  announceLevel,
  onSaveImage,
  onCopyImage,
  composerToolbar,
  emptyStateActions,
  banner,
  emptyState,
  streamHeader,
  streamFooter,
  streamTestId = "chat-message-stream",
  streamRole,
  streamAriaLabel,
  backTestId = "thread-header-back",
  backLabel = "Back",
  attachmentPreviewUrl,
  composerSettings,
  composerCardHeader,
  composerCardNotice,
  composerCardOverlay,
  composerAttachDisabled,
  composerAttachTitle,
  composerAttachAccept,
  composerSubmitDisabled,
  composerSubmitting,
  composerInputTestId,
  composerSendTestId,
  composerStopTestId,
  composerAttachTestId,
  composerFileInputTestId,
  composerStopping,
  composerOffline,
  paneClaim,
}) => {
  const density = useChatDensity();
  const desktop = density === "desktop";
  const dc = chatDensityClasses(density);
  const scrollContainerRef = useRef<HTMLDivElement>(null);
  const composerRef = useRef<MobileChatComposerHandle | null>(null);
  const bindComposer = useCallback(
    (handle: MobileChatComposerHandle | null) => {
      composerRef.current = handle;
      if (composerHandleRef) composerHandleRef.current = handle;
    },
    [composerHandleRef],
  );

  const [internalDraft, setInternalDraft] = useState("");
  const isDraftControlled = draft !== undefined;
  const activeDraft = isDraftControlled ? draft : internalDraft;

  const handleDraftChange = useCallback(
    (next: string) => {
      if (!isDraftControlled) {
        setInternalDraft(next);
      }
      onDraftChange?.(next);
    },
    [isDraftControlled, onDraftChange],
  );

  const handleSelectStarter = useCallback(
    (promptText: string) => {
      if (!isDraftControlled) {
        setInternalDraft(promptText);
      }
      onDraftChange?.(promptText);
      composerRef.current?.focus();
    },
    [isDraftControlled, onDraftChange],
  );

  const [isAtBottom, setIsAtBottom] = useState(true);
  const [showScrollPill, setShowScrollPill] = useState(false);
  // Announced to screen readers when a running turn ends; aria-busy alone says nothing then.
  const [turnAnnouncement, setTurnAnnouncement] = useState("");
  const wasRunningRef = useRef(isRunning);
  // True from the moment a running turn ends until the next one starts: the live turn's
  // transcript row is idle then, which is what makes the per-turn announcer say Done. Opening a
  // thread whose turns already finished announces nothing, because no turn ended here.
  const [liveTurnEnded, setLiveTurnEnded] = useState(false);
  // the viewport as it was before this commit, so an older page can be anchored
  const viewportRef = useRef<TimelineViewportSnapshot>(EMPTY_VIEWPORT);
  // Active minimap turn index; only updated when the active turn actually changes.
  const [minimapCurrentIndex, setMinimapCurrentIndex] = useState<number | null>(null);
  const minimapCurrentIndexRef = useRef<number | null>(null);
  const updateMinimapCurrentIndex = useCallback((next: number | null) => {
    if (next !== minimapCurrentIndexRef.current) {
      minimapCurrentIndexRef.current = next;
      setMinimapCurrentIndex(next);
    }
  }, []);
  // Cached message element vertical offsets (invalidated on message list or layout resize) so non-virtualized scroll is O(log N) with zero DOM queries.
  const minimapOffsetsRef = useRef<{
    itemIndices: number[];
    tops: number[];
    monotonic: boolean;
    dirty: boolean;
  }>({ itemIndices: [], tops: [], monotonic: true, dirty: true });
  const minimapItemsRef = useRef<readonly { readonly id: string }[]>([]);

  const messageIndexById = useMemo(() => {
    const map = new Map<string, number>();
    for (let i = 0; i < messages.length; i += 1) {
      map.set(messages[i]!.id, i);
    }
    return map;
  }, [messages]);
  const minimapMessages = useMemo(
    () => messages.filter((msg) => msg.customContent === undefined),
    [messages],
  );
  const minimapItems = useMemo(() => deriveTimelineMinimapItems(minimapMessages), [minimapMessages]);
  minimapItemsRef.current = minimapItems;
  useEffect(() => {
    minimapOffsetsRef.current.dirty = true;
  }, [minimapItems, messages.length]);
  const minimapUserMessageIndices = useMemo(() => {
    const indices: number[] = [];
    for (const item of minimapItems) {
      const idx = messageIndexById.get(item.id);
      if (idx !== undefined) indices.push(idx);
    }
    return indices;
  }, [minimapItems, messageIndexById]);

  const [hasScrollViewport, setHasScrollViewport] = useState(true);
  useLayoutEffect(() => {
    const el = scrollContainerRef.current;
    if (!el) return;
    const syncHeight = () => {
      const height = el.clientHeight || el.getBoundingClientRect().height;
      const next = height > 0;
      setHasScrollViewport((prev) => (prev === next ? prev : next));
    };
    syncHeight();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(syncHeight);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  const shouldVirtualize = messages.length > CHAT_VIRTUALIZE_THRESHOLD && hasScrollViewport;
  const rowVirtualizer = useVirtualizer({
    count: shouldVirtualize ? messages.length : 0,
    enabled: shouldVirtualize,
    getScrollElement: () => scrollContainerRef.current,
    estimateSize: () => CHAT_VIRTUAL_ESTIMATED_ROW_PX,
    gap: CHAT_VIRTUAL_ROW_GAP_PX,
    overscan: CHAT_VIRTUAL_OVERSCAN,
    initialRect: { width: 800, height: 640 },
    getItemKey: (index) => messages[index]?.id ?? index,
  });
  const virtualItems = shouldVirtualize ? rowVirtualizer.getVirtualItems() : [];
  const useVirtualizedList = shouldVirtualize && virtualItems.length > 0;
  // t3code's visit model: messages that arrived while the reader was scrolled away stay
  // unread, and one divider marks where they begin.
  const [visit, setVisit] = useState<ThreadVisitState>(EMPTY_VISIT);
  useEffect(() => {
    setVisit((previous) => advanceVisit(previous, messages, isAtBottom));
  }, [messages, isAtBottom]);

  // Set while a scroll to the end is on its way: positions it passes through are not the reader
  // leaving the end. The reader's own scroll or a jump elsewhere clears it.
  const headingToEndRef = useRef(false);
  const leaveEnd = useCallback(() => {
    headingToEndRef.current = false;
  }, []);

  // Only a press on the pill animates; following a stream jumps, and reduced motion never animates.
  // A virtualized stream always jumps: rows measured on the way would fight the animation.
  // Only the stream itself scrolls, since scrollIntoView also moves the page under an iOS keyboard.
  const scrollToBottom = useCallback(
    (smooth = false) => {
      const el = scrollContainerRef.current;
      if (!el) return;
      if (el.scrollHeight - el.scrollTop - el.clientHeight > 1) headingToEndRef.current = true;
      el.scrollTo({
        top: el.scrollHeight,
        behavior: smooth && !useVirtualizedList && !prefersReducedMotion() ? "smooth" : "auto",
      });
    },
    [useVirtualizedList],
  );

  const minimapRafRef = useRef<number | null>(null);
  useEffect(() => () => {
    if (minimapRafRef.current !== null) {
      window.cancelAnimationFrame(minimapRafRef.current);
      minimapRafRef.current = null;
    }
  }, []);

  const handleScroll = useCallback(() => {
    const el = scrollContainerRef.current;
    if (!el) return;

    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (distanceFromBottom <= 1) headingToEndRef.current = false;
    const atBottom = headingToEndRef.current || distanceFromBottom < FOLLOW_THRESHOLD_PX;
    viewportRef.current = snapshotViewport(el.scrollTop, el.scrollHeight, el.clientHeight, messages);
    if (minimapVisible() && minimapRafRef.current === null) {
      minimapRafRef.current = window.requestAnimationFrame(() => {
        minimapRafRef.current = null;
        const container = scrollContainerRef.current;
        if (!container || !minimapVisible()) return;
        if (minimapItems.length === 0) {
          updateMinimapCurrentIndex(null);
          return;
        }
        if (shouldVirtualize) {
          const vItems = rowVirtualizer.getVirtualItems();
          if (vItems.length === 0) {
            updateMinimapCurrentIndex(null);
            return;
          }
          const midLine = container.scrollTop + container.clientHeight / 2;
          let activeMsgIndex = vItems[0]!.index;
          for (let i = 0; i < vItems.length; i += 1) {
            const item = vItems[i]!;
            if (item.start <= midLine) {
              activeMsgIndex = item.index;
            } else {
              break;
            }
          }
          updateMinimapCurrentIndex(
            resolveMinimapIndexFromMessageIndex(minimapUserMessageIndices, activeMsgIndex),
          );
          return;
        }
        const cache = minimapOffsetsRef.current;
        if (cache.dirty) {
          const items = minimapItemsRef.current;
          const indexById = new Map<string, number>();
          for (let i = 0; i < items.length; i += 1) {
            indexById.set(items[i]!.id, i);
          }
          const itemIndices: number[] = [];
          const tops: number[] = [];
          let monotonic = true;
          let prevTop = -Infinity;
          if (indexById.size > 0) {
            const containerRect = container.getBoundingClientRect();
            const scrollTop = container.scrollTop;
            const nodes = container.querySelectorAll<HTMLElement>("[data-message-id]");
            for (let i = 0; i < nodes.length; i += 1) {
              const node = nodes[i]!;
              const id = node.dataset.messageId;
              if (!id) continue;
              const itemIndex = indexById.get(id);
              if (itemIndex === undefined) continue;
              const top = node.getBoundingClientRect().top - containerRect.top + scrollTop;
              if (!Number.isFinite(top)) continue;
              if (top < prevTop) monotonic = false;
              prevTop = top;
              itemIndices.push(itemIndex);
              tops.push(top);
            }
          }
          cache.itemIndices = itemIndices;
          cache.tops = tops;
          cache.monotonic = monotonic;
          cache.dirty = false;
        }
        const line = container.scrollTop + container.clientHeight / 2;
        let nextIndex: number | null = null;
        if (cache.monotonic) {
          nextIndex = resolveTimelineMinimapIndexBinarySearch(cache.tops, cache.itemIndices, line);
        } else {
          for (let i = 0; i < cache.tops.length; i += 1) {
            if (cache.tops[i]! <= line) nextIndex = cache.itemIndices[i]!;
          }
        }
        updateMinimapCurrentIndex(nextIndex);
      });
    }
    setIsAtBottom(atBottom);
    setShowScrollPill(!atBottom);
  }, [messages, minimapItems, minimapUserMessageIndices, rowVirtualizer, shouldVirtualize, updateMinimapCurrentIndex]);

  useEffect(() => {
    const wasRunning = wasRunningRef.current;
    wasRunningRef.current = isRunning;
    if (isRunning) {
      // cleared so the next finished turn is a text change and is announced again
      setTurnAnnouncement("");
      setLiveTurnEnded(false);
      return;
    }
    if (!wasRunning) return;
    setLiveTurnEnded(true);
    // With a level, the live turn's own announcer (t3code ThreadActivityAnnouncer) says Done;
    // this region is the fallback for an owner that supplies no level, and two live regions
    // saying the same thing would be read twice.
    if (announceLevel !== undefined) return;
    const last = messages[messages.length - 1];
    setTurnAnnouncement(last?.role === "assistant" ? "Assistant finished responding." : "");
  }, [isRunning, messages, announceLevel]);

  // An older page lands ABOVE what the reader is looking at: keep their place instead of
  // jumping. A page that lands below keeps the bottom-follow rule.
  useLayoutEffect(() => {
    const el = scrollContainerRef.current;
    if (!el) return;
    const previous = viewportRef.current;
    const anchor = anchoredScrollTop(previous, messages, el.scrollHeight, el.scrollTop);
    if (anchor !== null) {
      // an animated anchor would show the reader's place jump
      el.style.scrollBehavior = "auto";
      el.scrollTop = anchor;
      el.style.scrollBehavior = "";
    }
    viewportRef.current = snapshotViewport(el.scrollTop, el.scrollHeight, el.clientHeight, messages);
  }, [messages]);

  // Set by a pill press: its own smooth scroll already heads to the bottom, so the follow effect
  // that the press re-runs (isAtBottom flips) must not cut that animation short with a jump.
  const pillScrollRef = useRef(false);
  useEffect(() => {
    if (pillScrollRef.current) {
      pillScrollRef.current = false;
      return;
    }
    if (isAtBottom) {
      scrollToBottom(false);
    }
  }, [messages, isRunning, activityState, isAtBottom, scrollToBottom, promptCard]);

  // The person's own message is what they want to see next, wherever they were reading.
  const followSent = (taken: boolean | void) => {
    if (taken !== false) {
      setIsAtBottom(true);
      setShowScrollPill(false);
      scrollToBottom(false);
    }
    return taken;
  };

  // An image that finishes loading, a card that opens or the keyboard changes the heights without a
  // new message; a reader who was at the end stays there.
  const isAtBottomRef = useRef(isAtBottom);
  isAtBottomRef.current = isAtBottom;
  useEffect(() => {
    const stream = scrollContainerRef.current;
    if (!stream) return;
    const observer = new ResizeObserver(() => {
      minimapOffsetsRef.current.dirty = true;
      if (isAtBottomRef.current) scrollToBottom(false);
    });
    observer.observe(stream);
    if (stream.firstElementChild) observer.observe(stream.firstElementChild);
    return () => observer.disconnect();
  }, [scrollToBottom]);

  const hasMessages = messages.length > 0;
  const starterPrompts = chatStarterPrompts(agentType, worktreeLabel);
  // The page discloses abandoned branches once; a turn never repeats them.
  const abandoned = useMemo(
    () => pageAbandoned ?? aggregateReferenceAbandoned(messages),
    [pageAbandoned, messages],
  );

  // PageUp/PageDown page the stream itself (the composer pages its own text); IME-buffered
  // keydowns are refused, matching the reference page-scroll controller.
  const pageScrollCancelRef = useRef<(() => void) | null>(null);
  useEffect(() => () => pageScrollCancelRef.current?.(), []);
  const handlePageKey = useCallback((event: React.KeyboardEvent<HTMLDivElement>) => {
    const el = scrollContainerRef.current;
    if (!el) return;
    const native = event.nativeEvent as KeyboardEvent;
    const key: PageScrollKey | null = timelinePageScrollKey(
      {
        key: event.key,
        defaultPrevented: event.defaultPrevented,
        altKey: event.altKey,
        ctrlKey: event.ctrlKey,
        metaKey: event.metaKey,
        shiftKey: event.shiftKey,
        isComposing: native.isComposing,
        keyCode: event.keyCode,
      },
      { scrollTop: el.scrollTop, scrollHeight: el.scrollHeight, clientHeight: el.clientHeight },
    );
    if (!key) return;
    event.preventDefault();
    headingToEndRef.current = false;
    pageScrollCancelRef.current?.();
    pageScrollCancelRef.current = animatePageScroll(el, key, prefersReducedMotion(), {
      now: () => performance.now(),
      requestFrame: (callback) => window.requestAnimationFrame(callback),
      cancelFrame: (handle) => window.cancelAnimationFrame(handle as number),
    });
  }, []);

  const navigateToMessage = useCallback(
    (messageId: string) => {
      headingToEndRef.current = false;
      if (shouldVirtualize) {
        const index = messageIndexById.get(messageId);
        if (index !== undefined) {
          rowVirtualizer.scrollToIndex(index, { align: "start" });
          return;
        }
      }
      const el = scrollContainerRef.current;
      const target = el?.querySelector<HTMLElement>(`[data-message-id="${CSS.escape(messageId)}"]`);
      target?.scrollIntoView({ block: "start" });
    },
    [shouldVirtualize, messageIndexById, rowVirtualizer],
  );

  const threadFind = useThreadFind();
  const activeFindMessageId = threadFind?.active?.messageId;
  useEffect(() => {
    if (!activeFindMessageId) return;
    headingToEndRef.current = false;
    if (!shouldVirtualize) return;
    const index = messageIndexById.get(activeFindMessageId);
    if (index !== undefined) {
      rowVirtualizer.scrollToIndex(index, { align: "center" });
    }
  }, [shouldVirtualize, activeFindMessageId, messageIndexById, rowVirtualizer]);

  // A cited selection goes into the message box, not the clipboard: the reader is annotating
  // the prompt they are about to send.
  const handleCiteSelection = useCallback((citation: CitationInsert) => {
    citeIntoComposer(composerRef.current, citation, onCiteSelection);
  }, [onCiteSelection]);

  const decisionItems = useMemo((): DecisionShelfItem[] => {
    const items: DecisionShelfItem[] = [];
    if (promptCard !== undefined && promptCard !== null) {
      const key = React.isValidElement(promptCard) && promptCard.key !== null ? String(promptCard.key) : "prompt";
      items.push({ id: `prompt:${key}`, label: CHAT_COPY.needsYourAnswer, tone: "danger", content: promptCard });
    }
    return decisionCards === undefined ? items : [...items, ...decisionCards];
  }, [decisionCards, promptCard]);

  const composerParity = composerSeams({
    chipSources,
    permissionControl,
    executionModeControl,
    thinkingControl,
    sentPrompts,
    onInterrupt,
    onEditQueued,
    onRemoveQueued,
    onSendQueuedNow,
    onRetryQueued,
    onInterruptQueued,
  });
  const messageParity = messageSeams({
    onCiteSelection: handleCiteSelection,
    toolCallVisibility,
    announceLevel,
    onSaveImage,
    onCopyImage,
    onOpenFile,
    onOpenExternal,
  });

  // The project name t3code's draft hero headings carry: the pane's worktree, else the workspace.
  const heroProject = workspaceLabel?.trim() || worktreeLabel?.trim() || null;

  // Zen keeps the reply that closes a turn; a legacy turn carries no phase to say which it is.
  const finalIds = useMemo(() => finalReplyIds(messages), [messages]);
  // One filtered array per reply: a new one on every key press would draw each reply again.
  const visibleToolCalls = useMemo(() => {
    type ToolCalls = MobileChatMessageProps["toolCalls"];
    const filtered = new WeakMap<NonNullable<ToolCalls>, { readonly calls: ToolCalls }>();
    return (toolCalls: ToolCalls): ToolCalls => {
      if (!toolCalls) return toolCalls;
      let kept = filtered.get(toolCalls);
      if (!kept) {
        kept = { calls: applyToolCallVisibility(toolCallVisibility, toolCalls) };
        filtered.set(toolCalls, kept);
      }
      return kept.calls;
    };
  }, [toolCallVisibility]);
  const contextLimit = composerCapabilities?.models?.choices.find((choice) => choice.id === composerCapabilities.models?.current)?.contextTokens;
  const contextUsage = useMemo(() => {
    const spent = latestReferenceTokenUsage(messages);
    if (!contextLimit && spent === null) return null;
    return { usedTokens: spent?.contextTokens, limitTokens: contextLimit, detail: spent?.detailLabel };
  }, [contextLimit, messages]);
  const resolvedHeaderSubtitle = headerSubtitle
    ? headerSubtitle
    : workspaceLabel
      ? `${workspaceLabel}${worktreeLabel ? ` · ${worktreeLabel}` : ""}`
      : null;

  // A message the agent has not answered yet opens a turn of its own: its activity shows under it,
  // never on the answer to the message before.
  const unanswered = isRunning && messages[messages.length - 1]?.role === "user";
  // The live turn is the last assistant row: while the pane runs, that row carries the pane's
  // activity so the announcer can read it, and the moment the turn ends it goes idle, which is
  // what says Done. A turn opened after it finished announces nothing.
  const lastAssistantIndex = (() => {
    if (unanswered) return -1;
    for (let index = messages.length - 1; index >= 0; index -= 1) {
      if (messages[index]!.role === "assistant") return index;
    }
    return -1;
  })();
  // The turn is as old as the message that opened it, however late this view was opened.
  const liveTurnStartedAt = (() => {
    const opened = isRunning ? [...messages].reverse().find((message) => message.role === "user")?.timestamp : undefined;
    const at = opened === undefined ? Number.NaN : new Date(opened).getTime();
    return Number.isFinite(at) ? at : null;
  })();
  const liveTurnState: ActivityState | undefined = isRunning
    ? activityState === "idle"
      ? undefined
      : activityState
    : liveTurnEnded
      ? "idle"
      : undefined;

  // The header's branch and pull-request chips; the phone, whose top bar replaces the header, draws them in a row.
  // The header already names the checkout, so a branch of the same name says nothing new.
  const branchChip = headerBranch && headerBranch !== worktreeLabel?.trim() ? headerBranch : null;
  const checkoutChips = (
    <>
    {branchChip ? (
      <span
        data-testid="chat-header-branch"
        title={branchChip}
        className="inline-flex h-6 max-w-[10rem] shrink-0 items-center gap-1 rounded-md border border-chat-border bg-chat-surface px-1.5 font-mono text-[11px] text-chat-foreground-secondary"
      >
        <GitBranch aria-hidden="true" className="size-3 shrink-0" />
        <span className="truncate">{branchChip}</span>
      </span>
    ) : null}

    {headerPr ? (() => {
      const prText = headerPr.label?.trim() || `#${headerPr.number}`;
      const safeUrl = headerPr.url ? safeExternalUrl(headerPr.url) : null;
      const prTone =
        headerPr.state === "merged"
          ? "text-chat-primary"
          : headerPr.state === "closed"
            ? "text-chat-foreground-tertiary"
            : "text-status-success";
      const prClass = cn(
        "inline-flex h-6 max-w-[9rem] shrink-0 items-center gap-1 rounded-md border border-chat-border bg-chat-surface px-1.5 font-mono text-[11px] transition-colors",
        prTone,
        !desktop && safeUrl && "min-h-11",
        safeUrl && "hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
      );
      if (safeUrl && onOpenExternal) {
        return (
          <button
            type="button"
            data-testid="chat-header-pr"
            data-pr-state={headerPr.state}
            title={prText}
            onClick={(event) => {
              if (event.shiftKey || event.metaKey || event.ctrlKey) {
                onOpenExternal(safeUrl, {
                  shiftKey: event.shiftKey,
                  modifierKey: event.metaKey || event.ctrlKey,
                });
              } else {
                onOpenExternal(safeUrl);
              }
            }}
            className={prClass}
          >
            <GitPullRequest aria-hidden="true" className="size-3 shrink-0" />
            <span className="truncate">{prText}</span>
          </button>
        );
      }
      if (safeUrl) {
        return (
          <a
            data-testid="chat-header-pr"
            data-pr-state={headerPr.state}
            href={safeUrl}
            target="_blank"
            rel="noopener noreferrer"
            onClick={handleExternalLinkClick}
            title={prText}
            className={prClass}
          >
            <GitPullRequest aria-hidden="true" className="size-3 shrink-0" />
            <span className="truncate">{prText}</span>
          </a>
        );
      }
      return (
        <span
          data-testid="chat-header-pr"
          data-pr-state={headerPr.state}
          title={prText}
          className={prClass}
        >
          <GitPullRequest aria-hidden="true" className="size-3 shrink-0" />
          <span className="truncate">{prText}</span>
        </span>
      );
    })() : null}
    </>
  );

  return (
    <div
      data-testid="mobile-chat-workspace"
      data-workspace-area="conversation"
      data-chat-density={density}
      data-chat-scope=""
      {...paneClaim.claimProps}
      className={cn(
        "relative flex flex-col w-full h-full min-h-0 bg-chat-screen text-chat-foreground overflow-hidden",
        className
      )}
    >
      <ThreadFindBar />
      {showHeader && (
      <header
        data-testid="mobile-chat-header"
        data-chat-header=""
        className={cn(
          "z-10 flex shrink-0 select-none items-center justify-between gap-2 border-b border-chat-border bg-chat-screen",
          dc.header,
        )}
      >
        <div className="flex min-w-0 flex-1 items-center gap-2">
          {onBack && (
            <button
              type="button"
              data-testid={backTestId}
              aria-label={backLabel}
              onClick={onBack}
              className="flex size-11 shrink-0 items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              <ChevronLeft className="size-4" aria-hidden="true" />
            </button>
          )}
          {desktop && heroProject ? (
            <span
              aria-hidden="true"
              data-slot="project-monogram"
              className="flex size-5 shrink-0 items-center justify-center rounded-md bg-chat-surface-hover text-[11px] font-semibold uppercase text-chat-foreground-secondary"
            >
              {heroProject.slice(0, 1)}
            </span>
          ) : null}
          <div className={cn("flex min-w-0", dc.headerTitleGroup, !onBack && dc.headerTitleAlone)}>
            {desktop ? (
              <>
                {resolvedHeaderSubtitle ? (
                  <>
                    <span
                      data-testid="chat-header-subtitle"
                      className={cn("min-w-0 shrink truncate", dc.headerSubtitle)}
                    >
                      {resolvedHeaderSubtitle}
                    </span>
                    <span aria-hidden="true" className="shrink-0 text-xs text-chat-foreground-tertiary">
                      /
                    </span>
                  </>
                ) : null}
                <h2 className={cn("min-w-10 flex-1 truncate tracking-tight text-chat-foreground", dc.headerTitle)}>
                  {headerTitle ?? CHAT_COPY.chat}
                </h2>
              </>
            ) : (
              <>
                <h2 className={cn("truncate tracking-tight text-chat-foreground", dc.headerTitle)}>
                  {headerTitle ?? CHAT_COPY.chat}
                </h2>
                {resolvedHeaderSubtitle ? (
                  <span
                    data-testid="chat-header-subtitle"
                    className={cn("truncate", dc.headerSubtitle)}
                  >
                    {resolvedHeaderSubtitle}
                  </span>
                ) : null}
              </>
            )}
          </div>
        </div>

        {/* In a narrow column the activity gives way first: the actions stay inside the header. */}
        <div className="flex min-w-0 items-center gap-1.5">
          {/* The conversation already says it at its end while a turn runs. */}
          {activityState !== "idle" && !isRunning && (
            <div className="min-w-0 overflow-hidden">
              <ActivityIndicator state={activityState} label={activityLabel} />
            </div>
          )}

          {desktop ? checkoutChips : null}

          {headerActions}
        </div>
      </header>
      )}

      {!showHeader && !desktop && (branchChip || headerPr) ? (
        <div data-testid="chat-checkout-row" className="flex shrink-0 items-center gap-1.5 border-b border-chat-border px-3 py-1">
          {checkoutChips}
        </div>
      ) : null}

      {banner ? <div className="shrink-0">{banner}</div> : null}

      <div data-testid="chat-turn-announcer" role="status" aria-live="polite" className="sr-only">
        {turnAnnouncement}
      </div>

      <div
        ref={scrollContainerRef}
        onScroll={handleScroll}
        onWheel={leaveEnd}
        onPointerDown={leaveEnd}
        onKeyDown={handlePageKey}
        data-testid={streamTestId}
        role={streamRole}
        aria-label={streamAriaLabel}
        aria-busy={isRunning}
        // Positioned, so visually hidden text inside a message scrolls with it instead of
        // stretching the screen, which focusing the message box would then scroll away.
        className={cn(
          "messages-timeline-scroll relative flex-1 min-h-0 overflow-y-auto overscroll-contain select-text",
          dc.streamPadding,
        )}
      >
        <div
          data-testid="chat-reading-column"
          className={cn("mx-auto flex min-h-full w-full flex-col space-y-3.5", dc.columnWidth)}
        >
        {streamHeader}
        {/* The empty-state hero carries the "no chat to show" warning; the minimal phone canvas has
            no hero, so the warning stays here or the reason the chat is empty is never shown. */}
        {warnings && warnings.length > 0 && (hasMessages || minimalEmptyState || !warnings.some((w) => /no chat to show/i.test(w))) ? (
          <div
            data-testid="chat-history-warning"
            role="status"
            className="mb-3 rounded-lg bg-chat-surface px-3 py-2 text-xs leading-relaxed text-chat-foreground-secondary"
          >
            {warnings.join(" ")}
          </div>
        ) : null}
        {pageDisclosure !== null ? (
          <ReferenceDisclosureBanner disclosure={pageDisclosure} />
        ) : null}
        {abandoned !== null ? (
          <ReferenceAbandonedBranchDisclosure abandoned={abandoned} />
        ) : null}
        {/* Older turns are prepended, so the control that fetches them sits above them. */}
        {hasOlderPage || loadedOlder ? (
          <ReferenceOlderPageControl
            hasOlder={hasOlderPage}
            loadedOlder={loadedOlder}
            state={olderState}
            onLoadOlder={onLoadOlder}
          />
        ) : null}
        {!hasMessages ? emptyState !== undefined ? (
          emptyState
        ) : minimalEmptyState ? (
          <div data-testid="chat-empty-state" className="flex-1" />
        ) : (
          /* Centered in the room the stream really has. A viewport-height floor (40vh) ignores the
             soft keyboard, which shrinks the visual viewport but not vh, and pushed the heading
             below the composer; as a flex filler it starts at the top once room runs out. */
          <div
            data-testid="chat-empty-state"
            className="mx-auto flex w-full max-w-2xl flex-1 flex-col items-center justify-center gap-5 px-2 select-text"
          >
            {/* t3code's DraftHeroProjectHeading: one question naming the project, centered. */}
            <div data-testid="chat-draft-hero" className="w-full text-center">
              <h1 className="text-2xl font-normal tracking-tight text-chat-foreground sm:text-3xl">
                {heroProject ? (
                  <>
                    What should we build in{" "}
                    <span className="font-medium">{heroProject}</span>?
                  </>
                ) : (
                  "What should we build?"
                )}
              </h1>
              {emptyStateActions ? (
                <p className="mx-auto mt-2 max-w-xs text-xs leading-relaxed text-chat-foreground-secondary">
                  {tr("Type a message below to start chatting, or pick an agent.", "아래에 메시지를 입력해 대화를 시작하거나 에이전트를 고르세요.")}
                </p>
              ) : warnings && warnings.some((w) => /no chat to show/i.test(w)) ? (
                <p
                  data-testid="chat-history-warning"
                  role="status"
                  className="mx-auto mt-3 max-w-md text-xs leading-relaxed text-chat-foreground-secondary"
                >
                  {warnings.join(" ")}
                </p>
              ) : (
                <p className="mt-2.5 text-sm text-chat-foreground-secondary">
                  {tr("Messages go to the agent in this session's terminal.", "메시지는 이 세션 터미널의 에이전트에게 갑니다.")}
                </p>
              )}
              {emptyStateActions ? (
                <div className="mt-4 flex flex-wrap items-center justify-center gap-2">
                  {emptyStateActions}
                </div>
              ) : null}
            </div>
            {starterPrompts.length > 0 ? (
            <div className="mt-3 flex flex-col gap-2 w-full">
              {starterPrompts.map((prompt) => (
                <button
                  key={prompt}
                  type="button"
                  data-testid="chat-empty-starter"
                  aria-label={prompt}
                  onClick={() => handleSelectStarter(prompt)}
                  className="flex items-center text-left min-h-11 w-full px-3 py-2.5 rounded-lg border border-chat-border bg-chat-surface hover:bg-chat-surface-hover active:bg-chat-surface-raised text-[0.9375rem] text-chat-foreground transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  {prompt}
                </button>
              ))}
            </div>
            ) : null}
          </div>
        ) : (
          <>
            {useVirtualizedList ? (
              <div
                data-testid="chat-virtual-list"
                style={{
                  height: `${rowVirtualizer.getTotalSize()}px`,
                  position: "relative",
                  width: "100%",
                }}
              >
                {virtualItems.map((virtualRow) => {
                  const index = virtualRow.index;
                  const msg = messages[index];
                  if (!msg) return null;
                  return (
                    <div
                      key={virtualRow.key}
                      data-index={index}
                      ref={rowVirtualizer.measureElement}
                      data-message-id={msg.id}
                      data-timeline-row-kind="message"
                      className="last:[&_article]:mb-0"
                      style={{
                        position: "absolute",
                        top: 0,
                        left: 0,
                        width: "100%",
                        transform: `translateY(${virtualRow.start}px)`,
                      }}
                    >
                      {visit.watermarkId === msg.id ? <ThreadVisitWatermark /> : null}
                      <MobileChatMessage
                        id={msg.id}
                        role={msg.role}
                        content={msg.content}
                        timestamp={msg.timestamp}
                        lastActivityAt={msg.lastActivityAt}
                        avatarUrl={msg.avatarUrl}
                        senderName={msg.senderName}
                        attachments={msg.attachments}
                        toolCalls={visibleToolCalls(msg.toolCalls)}
                        activityState={
                          msg.activityState ??
                          (index === lastAssistantIndex ? liveTurnState : undefined)
                        }
                        activityLabel={msg.activityLabel}
                        activityStartedAt={index === lastAssistantIndex ? liveTurnStartedAt : null}
                        isStreaming={msg.isStreaming}
                        durationLabel={msg.durationLabel}
                        durationStartedAt={msg.durationStartedAt}
                        pending={msg.pending ?? msg.id.startsWith("pending-")}
                        pendingLabel={msg.pendingLabel}
                        referenceParts={msg.referenceParts}
                        referenceSource={msg.referenceSource}
                        referenceMeta={msg.referenceMeta}
                        referenceContext={referenceContext}
                        isTurnFinalReply={msg.isTurnFinalReply ?? finalIds.has(msg.id)}
                        customContent={msg.customContent}
                        headerSlot={msg.headerSlot}
                        footerSlot={msg.footerSlot}
                        turnTestId={msg.turnTestId}
                        turnStatus={msg.turnStatus}
                        {...messageParity}
                      />
                    </div>
                  );
                })}
              </div>
            ) : (
              messages.map((msg, index) => (
                <div key={msg.id} data-message-id={msg.id} data-timeline-row-kind="message" className="last:[&_article]:mb-0">
                  {visit.watermarkId === msg.id ? <ThreadVisitWatermark /> : null}
                  <MobileChatMessage
                    id={msg.id}
                    role={msg.role}
                    content={msg.content}
                    timestamp={msg.timestamp}
                    lastActivityAt={msg.lastActivityAt}
                    avatarUrl={msg.avatarUrl}
                    senderName={msg.senderName}
                    attachments={msg.attachments}
                    toolCalls={visibleToolCalls(msg.toolCalls)}
                    // The live turn is the last assistant row: it is the one whose end is announced.
                    // A row that carries its own state keeps it.
                    activityState={
                      msg.activityState ??
                      (index === lastAssistantIndex ? liveTurnState : undefined)
                    }
                    activityLabel={msg.activityLabel}
                    activityStartedAt={index === lastAssistantIndex ? liveTurnStartedAt : null}
                    isStreaming={msg.isStreaming}
                    durationLabel={msg.durationLabel}
                    durationStartedAt={msg.durationStartedAt}
                    pending={msg.pending ?? msg.id.startsWith("pending-")}
                    pendingLabel={msg.pendingLabel}
                    referenceParts={msg.referenceParts}
                    referenceSource={msg.referenceSource}
                    referenceMeta={msg.referenceMeta}
                    referenceContext={referenceContext}
                    isTurnFinalReply={msg.isTurnFinalReply ?? finalIds.has(msg.id)}
                    customContent={msg.customContent}
                    headerSlot={msg.headerSlot}
                    footerSlot={msg.footerSlot}
                    turnTestId={msg.turnTestId}
                    turnStatus={msg.turnStatus}
                    {...messageParity}
                  />
                </div>
              ))
            )}
            {unanswered && liveTurnState ? (
              <div data-testid="chat-unanswered-activity" className="py-2">
                <ActivityIndicator state={liveTurnState} label={activityLabel} startedAt={liveTurnStartedAt} />
              </div>
            ) : null}
          </>
        )}

        {streamFooter}
        <div className="h-2 w-full" />
        </div>
      </div>

      <TimelineMinimap
        messages={minimapMessages}
        currentIndex={
          minimapCurrentIndex !== null && minimapCurrentIndex < minimapItems.length
            ? minimapCurrentIndex
            : null
        }
        onNavigate={navigateToMessage}
      />

      {/* With the keyboard up a phone leaves about 340px here: 60% holds the message box at its full
          height there, buttons included. A waiting decision takes more, so its answers show too. */}
      <footer
        hidden={readOnlyTranscript}
        className={cn(
          "relative z-20 min-h-0 shrink-0 flex-col",
          !readOnlyTranscript && "flex",
          decisionItems.length > 0 ? "max-h-[75%]" : "max-h-[60%]",
        )}
      >
        <div className="relative flex min-h-0 flex-1 flex-col">
          {showScrollPill && (
            <div className={cn("absolute z-20", desktop ? "-top-10 left-1/2 -translate-x-1/2" : "-top-14 right-3")}>
              <button
                type="button"
                data-testid="scroll-to-latest-pill"
                onClick={() => {
                  pillScrollRef.current = !isAtBottom;
                  setIsAtBottom(true);
                  scrollToBottom(true);
                }}
                className={cn(
                  "flex items-center gap-1.5 rounded-full bg-chat-surface-raised hover:bg-chat-surface-hover text-chat-foreground font-medium border border-chat-border transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  dc.scrollPill,
                )}
              >
                <ChevronDown aria-hidden="true" className="size-4" />
                <span>{tr("Scroll to end", "최신 메시지로 이동")}</span>
              </button>
            </div>
          )}
          {/* Scrolls on its own when the keyboard and large text leave less room than the composer needs. */}
          <div className={cn("flex min-h-0 flex-1 flex-col overflow-y-auto overscroll-contain", dc.footerGutter)}>
          <ContinuationStrip
            offers={continuationOffers}
            modes={continuationOffers ? undefined : continuationModes}
            held={continuationHeld}
            onContinue={onContinueInNewPane}
          />
          {decisionItems.length > 0 ? (
            // The card gives up height and scrolls inside, so the message box under it stays whole.
            <div data-testid="chat-decision-dock" className={cn("flex min-h-0 shrink flex-col overflow-y-auto overscroll-contain has-[[data-folded]]:shrink-0", dc.decisionDock)}>
              <DockedDecisionShelf items={decisionItems} />
            </div>
          ) : null}
          {composerToolbar}
          <MobileChatComposer
            ref={bindComposer}
            className="min-h-0 shrink"
            value={activeDraft}
            onValueChange={handleDraftChange}
            draftUnsaved={draftUnsaved}
            attachments={stagedFiles}
            onAttachFiles={onAttachFiles}
            showAttachments={showAttachments}
            attachmentPreviewUrl={attachmentPreviewUrl}
            onRemoveAttachment={onRemoveStagedFile}
            attaching={attaching}
            attachError={attachError}
            heldMessages={heldMessages}
            heldSendingIds={heldSendingIds}
            heldUnsaved={heldUnsaved}
            onEditHeld={onEditHeld}
            onSendHeld={onSendHeld}
            onRemoveHeld={onRemoveHeld}
            queuedMessages={queuedMessages}
            onCancelQueued={onCancelQueued}
            onQueue={onQueueMessage}
            onSteer={onSteerMessage && ((text) => followSent(onSteerMessage(text)))}
            promptOpen={promptCard !== undefined && promptCard !== null}
            warning={composerWarning}
            warningAction={composerWarningAction}
            onSend={(text) => followSent(onSendMessage(text))}
            harnessTrigger={harnessTrigger}
            contextUsage={contextUsage}
            tray={hasMessages ? null : (
              <ChatStartTray workspace={workspaceLabel} checkout={worktreeLabel ?? headerBranch} host={hostLabel} onOpenWorkspaces={onOpenWorkspaces} onOpenTerminal={onOpenTerminal} />
            )}
            voiceConversation={voiceConversation}
            onStop={onStopExecution}
            onInterrupt={onInterrupt}
            isRunning={isRunning}
            disabled={disabled}
            placeholder={composerPlaceholder ?? (hasMessages ? undefined : CHAT_COPY.askAnything)}
            composerCapabilities={composerCapabilities}
            agentType={agentType}
            harnessChoices={harnessChoices}
            onApplyControl={onApplyControl}
            controlNotice={controlNotice}
            dictationFence={dictationFence}
            dictationSuspended={dictationSuspended}
            hostStt={hostStt}
            keyboardOpen={keyboardOpen}
            settings={composerSettings}
            cardHeader={composerCardHeader}
            cardNotice={composerCardNotice}
            cardOverlay={composerCardOverlay}
            attachDisabled={composerAttachDisabled}
            attachTitle={composerAttachTitle}
            attachAccept={composerAttachAccept}
            submitDisabled={composerSubmitDisabled}
            submitting={composerSubmitting}
            inputTestId={composerInputTestId}
            sendTestId={composerSendTestId}
            stopTestId={composerStopTestId}
            attachTestId={composerAttachTestId}
            fileInputTestId={composerFileInputTestId}
            stopping={composerStopping}
            offline={composerOffline}
            {...composerParity}
          />
          </div>
        </div>
      </footer>
    </div>
  );
};
