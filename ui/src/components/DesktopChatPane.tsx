import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { X } from "lucide-react";
import {
  MobileChatWorkspace,
  type MobileChatWorkspaceProps,
  type ToolCallVisibility,
} from "../remote/chat/MobileChatWorkspace";
import {
  formatElementChipLabel,
  formatElementContextPrompt,
  formatElementDimensions,
  subscribeDesignElementContext,
  type DesignElementContextChip,
} from "../lib/designModeContext";
import type { MobileChatComposerHandle } from "../remote/chat/MobileChatComposer";
import type { ComposerHarnessChoices } from "../remote/chat/composer/composerTypes";
import { ReferencePromptCard } from "../remote/chat/ReferencePromptCard";
import type { DesktopChatIdentity, DesktopChatTransport } from "../lib/desktopChat";
import { DESKTOP_CHAT_REFRESH_FAILED } from "../lib/desktopChat";
import { useDesktopChat, type DesktopChatFileStaging } from "../lib/desktopChatLane";
import { chatHostRefusalOf } from "../lib/chatHostRefusal";
import { ChatHostRefusalBanner } from "../remote/chat/ChatHostRefusalBanner";
import { answerAttachSeam, composerControlsFromCapabilities } from "../remote/chat/workspace/seams";
import { referenceTargetKey } from "../remote/chat/referenceTypes";
import { referenceAnswerAttachmentStore } from "../remote/chat/promptAttach/referencePromptAttach";
import type { AnnounceLevel } from "../remote/chat/messages/announcer";
import { imageActionHandlers } from "../remote/chat/messages/imageActions";
import type { HostSttOption } from "../remote/chat/useMultiDictation";
import { usePaneChatPreferences } from "../lib/usePaneChatPreferences";
import {
  VOICE_SETTINGS_CHANGED_EVENT,
  type VoiceCallPort,
  type VoiceCallStatus,
} from "../lib/voiceCall";
import { desktopVoicePort } from "../lib/voiceCallPort";
import { useVoiceConversation } from "../lib/useVoiceConversation";
import {
  TOGGLE_CHAT_DICTATION_EVENT,
  type ToggleChatDictationDetail,
} from "../lib/useTerminalDictation";
import type { TerminalActivityState } from "../lib/activity";
import { listWorktreeCheckpoints, type WorktreeCheckpoint } from "../lib/tauri";
import type { TerminalSession } from "../lib/types";
import { isLocalManagedWorktree, matchCheckpointsToTurns } from "../lib/worktreeCheckpoints";
import {
  TurnRewindButton,
  WorktreeCheckpointsButton,
  type WorktreeCheckpointsApi,
} from "./WorktreeCheckpointsPopover";

function mergeContextVocabulary(
  base: readonly string[],
  extras: readonly (string | null | undefined)[],
): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const item of [...base, ...extras]) {
    const trimmed = item?.trim();
    if (!trimmed || seen.has(trimmed)) continue;
    seen.add(trimmed);
    out.push(trimmed);
  }
  return out;
}

function fallbackWorkspaceLabel(session: TerminalSession): string | undefined {
  const cwd = session.cwd?.trim();
  if (cwd) {
    const trimmed = cwd.replace(/[\\/]+$/, "");
    const parts = trimmed.split(/[\\/]/).filter(Boolean);
    const leaf = parts[parts.length - 1];
    if (leaf) return leaf;
  }
  const wsId = session.worktree?.wsId?.trim();
  return wsId && wsId.length > 0 ? wsId : undefined;
}

export interface DesktopChatPaneProps {
  readonly session: TerminalSession;
  /** The agent's observed turn state; absent means nothing has been observed, not running. */
  readonly activityState?: TerminalActivityState | null;
  readonly visible: boolean;
  /**
   * Whether the user is looking at this pane. A background tab or the other leaf of a split is
   * not, so its window-scoped shortcuts (Find) stay quiet. Defaults to `visible`.
   */
  readonly active?: boolean;
  /** Absent where the pane has no terminal view of its own to switch to. */
  readonly onViewTerminal?: () => void;
  /** Starts the pane's session again once it has ended. */
  readonly onRestartPane?: () => void;
  /** Leads to pairing a host that refused this chat. */
  readonly onOpenMachineSettings?: () => void;
  readonly transport: DesktopChatTransport;
  readonly identity: DesktopChatIdentity;
  readonly title?: string;
  readonly workspaceLabel?: string;
  readonly branchName?: string | null;
  readonly prBadge?: MobileChatWorkspaceProps["headerPr"];
  readonly continuationOffers?: MobileChatWorkspaceProps["continuationOffers"];
  readonly onContinueInNewPane?: MobileChatWorkspaceProps["onContinueInNewPane"];
  readonly continuationHeld?: boolean;
  readonly harnessChoices?: ComposerHarnessChoices;
  readonly hostStt?: HostSttOption | null;
  readonly pollMs?: number;
  readonly className?: string;
  readonly fileStaging?: DesktopChatFileStaging;
  /** The pane chat's tool-row preference (G4 owns its storage); `all` when the owner says nothing. */
  readonly toolCallVisibility?: ToolCallVisibility;
  /** A file path a turn names: the owner decides how to open it. */
  readonly onOpenFile?: (path: string, line?: number) => void;
  readonly onOpenExternal?: (url: string, meta?: { readonly shiftKey?: boolean; readonly modifierKey?: boolean }) => void;
  /** Screen reader announcements for the live turn (G4's level); absent announces nothing. */
  readonly announceLevel?: AnnounceLevel;
  /** Save/copy image bytes from the lightbox; without these it falls back to a download anchor. */
  readonly onSaveImage?: (src: string, name?: string) => void;
  readonly onCopyImage?: (src: string) => void;
  /** Pane-level controls drawn in the chat header beside its own (the owner's mode toggle). */
  readonly headerActions?: ReactNode;
  /** The composer's choices when the owner sets them itself instead of through the pane's agent. */
  readonly composerSettings?: MobileChatWorkspaceProps["composerSettings"];
  /** Notes under the header. */
  readonly banner?: ReactNode;
  /** Drawn instead of the new-chat hero while the transcript is empty. */
  readonly emptyState?: MobileChatWorkspaceProps["emptyState"];
  /** Decisions pinned above the composer beside the pane's own prompt. */
  readonly decisionCards?: MobileChatWorkspaceProps["decisionCards"];
  /** Adds what the owner of this mount knows about the transcript's rows. */
  readonly decorateMessages?: (messages: MobileChatWorkspaceProps["messages"]) => MobileChatWorkspaceProps["messages"];
  /** A conversation this person only reads. */
  readonly readOnly?: boolean;
  /** See [`UseDesktopChatArgs.readsWithoutAgent`]. */
  readonly readsWithoutAgent?: boolean;
  /** Told whether the transcript's last read failed; the owner then shows it and the pane draws no warning. */
  readonly onReconnecting?: (reconnecting: boolean) => void;
  /** Explicit voice conversation port (e.g. SupervisorChatSurface); omitted in regular coding tabs. */
  readonly voicePort?: VoiceCallPort | null;
  /** Optional checkpoint IPC override for worktree checkpoints and turn rewind actions. */
  readonly checkpointsApi?: WorktreeCheckpointsApi;
}

export function DesktopChatPane({
  session,
  activityState = null,
  visible,
  active,
  onViewTerminal,
  onRestartPane,
  onOpenMachineSettings,
  transport,
  identity,
  title,
  workspaceLabel,
  branchName = null,
  prBadge = null,
  continuationOffers,
  onContinueInNewPane,
  continuationHeld = false,
  harnessChoices,
  hostStt = null,
  pollMs,
  className,
  fileStaging,
  toolCallVisibility: propsToolCallVisibility,
  onOpenFile,
  onOpenExternal,
  announceLevel: propsAnnounceLevel,
  onSaveImage,
  onCopyImage,
  headerActions,
  composerSettings,
  banner,
  emptyState,
  decisionCards,
  decorateMessages,
  readOnly = false,
  readsWithoutAgent,
  onReconnecting,
  voicePort: ownVoicePort,
  checkpointsApi,
}: DesktopChatPaneProps) {
  const lane = useDesktopChat({ session, activityState, identity, transport, visible, pollMs, fileStaging, readsWithoutAgent });
  // A pane nobody pointed at is not the active one; a caller that says nothing gets the
  // single-pane behaviour (visible implies active).
  const paneActive = active ?? visible;
  // Settings -> Chat (t3code activity-log.md). The pane reads the persisted preferences itself,
  // so the stored value reaches every mount; an explicit prop still wins for a caller that
  // drives the setting from somewhere else.
  const preferences = usePaneChatPreferences();
  const toolCallVisibility = propsToolCallVisibility ?? preferences.toolCallVisibility;
  const announceLevel = propsAnnounceLevel ?? preferences.announceLevel;
  // t3code activity-log.md "Open an image": the lightbox saves or copies the bytes it shows.
  // The desktop app has no file-save IPC of its own for chat images, so the save is the same
  // anchor download the lightbox falls back to, and the copy is the async clipboard.
  const imageActions = useMemo(() => imageActionHandlers(), []);
  const paneRef = useRef<HTMLDivElement | null>(null);
  const composerRef = useRef<MobileChatComposerHandle | null>(null);
  const [designElementChips, setDesignElementChips] = useState<readonly DesignElementContextChip[]>([]);
  const [defaultVoicePort] = useState(() => (ownVoicePort === undefined ? desktopVoicePort() : null));

  useEffect(() => {
    if (!paneActive || readOnly || lane.exited) return;
    return subscribeDesignElementContext((chip) => {
      setDesignElementChips((prev) => {
        const deduped = prev.filter((item) => item.id !== chip.id);
        return [...deduped, chip].slice(-5);
      });
      composerRef.current?.focus();
    });
  }, [lane.exited, paneActive, readOnly]);

  const handleSendWithDesignContext = useCallback(
    (text: string): boolean | void => {
      if (designElementChips.length === 0) {
        return lane.send(text);
      }
      const blocks = designElementChips.map((chip) => formatElementContextPrompt(chip.payload)).join("\n\n");
      const trimmed = text.trim();
      const combined = trimmed ? `${blocks}\n\n${trimmed}` : blocks;
      const result = lane.send(combined);
      if (result !== false) {
        setDesignElementChips([]);
      }
      return result;
    },
    [designElementChips, lane],
  );

  const designChipsHeader = designElementChips.length > 0 ? (
    <div
      data-testid="chat-design-element-chips"
      aria-label="Inspected browser elements"
      className="flex flex-wrap items-center gap-1.5 border-b border-border/60 px-2.5 py-1.5"
    >
      {designElementChips.map((chip) => (
        <span
          key={chip.id}
          data-testid="chat-design-element-chip"
          className="inline-flex max-w-full items-center gap-1.5 rounded-md border border-primary/30 bg-primary/10 px-2 py-0.5 text-[11px] text-foreground"
        >
          {chip.payload.screenshotPngBase64 ? (
            <img
              alt={`${chip.payload.tagName} preview`}
              src={`data:image/png;base64,${chip.payload.screenshotPngBase64}`}
              className="size-4 shrink-0 rounded-sm border border-border object-cover"
            />
          ) : null}
          <span className="truncate font-mono text-[11px]" title={chip.payload.selector}>
            {formatElementChipLabel(chip.payload)}
          </span>
          <span className="shrink-0 text-[10px] text-muted-foreground">
            {formatElementDimensions(chip.payload)}
          </span>
          <button
            type="button"
            aria-label={`Remove ${formatElementChipLabel(chip.payload)}`}
            onClick={() =>
              setDesignElementChips((prev) => prev.filter((item) => item.id !== chip.id))
            }
            className="shrink-0 rounded p-0.5 text-muted-foreground hover:bg-background/60 hover:text-foreground"
          >
            <X className="size-3" aria-hidden="true" />
          </button>
        </span>
      ))}
    </div>
  ) : undefined;
  const voicePort = ownVoicePort === undefined ? defaultVoicePort : ownVoicePort;
  // Regular coding agent tabs (`voicePort` omitted) use draft dictation via `hostStt`, never V1
  // auto-TTS conversation. Callers that explicitly pass `voicePort` (e.g. SupervisorChatSurface)
  // keep `voiceConversation`.
  const conversationPort = ownVoicePort !== undefined ? ownVoicePort : null;
  const voiceConversation = useVoiceConversation({ port: conversationPort, send: lane.send, messages: lane.messages });
  const [probedVoiceStatus, setProbedVoiceStatus] = useState<VoiceCallStatus | null>(null);
  useEffect(() => {
    if (hostStt !== null || ownVoicePort !== undefined || !voicePort) {
      setProbedVoiceStatus(null);
      return;
    }
    let alive = true;
    const probe = () => {
      void voicePort
        .status()
        .then((next) => {
          if (alive) setProbedVoiceStatus(next);
        })
        .catch(() => {
          if (alive) setProbedVoiceStatus(null);
        });
    };
    probe();
    window.addEventListener(VOICE_SETTINGS_CHANGED_EVENT, probe);
    return () => {
      alive = false;
      window.removeEventListener(VOICE_SETTINGS_CHANGED_EVENT, probe);
    };
  }, [hostStt, ownVoicePort, voicePort]);

  const worktreeLabel = session.worktree?.slug ?? undefined;
  const managedWorktree = isLocalManagedWorktree(session.workspaceId, session.worktree)
    ? session.worktree
    : null;
  const [worktreeCheckpoints, setWorktreeCheckpoints] = useState<WorktreeCheckpoint[]>([]);

  const loadCheckpoints = useCallback(async () => {
    if (!managedWorktree) {
      setWorktreeCheckpoints([]);
      return;
    }
    try {
      const listFn = checkpointsApi?.list ?? listWorktreeCheckpoints;
      const items = await listFn({ workspaceId: session.workspaceId, worktree: managedWorktree });
      setWorktreeCheckpoints(items);
    } catch {
      // Keep the chat pane responsive when checkpoints are unavailable.
    }
  }, [checkpointsApi, managedWorktree, session.workspaceId]);

  useEffect(() => {
    if (!visible || !managedWorktree) return;
    void loadCheckpoints();
  }, [visible, managedWorktree, lane.isRunning, lane.messages.length, loadCheckpoints]);

  const decoratedMessages = useMemo(() => {
    const base = decorateMessages ? decorateMessages(lane.messages) : lane.messages;
    if (!managedWorktree || worktreeCheckpoints.length === 0) return base;
    const byTurn = matchCheckpointsToTurns(base, worktreeCheckpoints);
    if (byTurn.size === 0) return base;
    return base.map((msg) => {
      const checkpoint = byTurn.get(msg.id);
      if (!checkpoint) return msg;
      const rewindButton = (
        <TurnRewindButton
          workspaceId={session.workspaceId}
          worktree={managedWorktree}
          checkpoint={checkpoint}
          restoreCheckpoint={checkpointsApi?.restore}
          onRestored={() => void loadCheckpoints()}
        />
      );
      return {
        ...msg,
        headerSlot: msg.headerSlot ? (
          <div className="flex flex-wrap items-center gap-1.5">
            {msg.headerSlot}
            {rewindButton}
          </div>
        ) : (
          rewindButton
        ),
      };
    });
  }, [
    checkpointsApi?.restore,
    decorateMessages,
    lane.messages,
    loadCheckpoints,
    managedWorktree,
    session.workspaceId,
    worktreeCheckpoints,
  ]);

  const effectiveHeaderActions = managedWorktree ? (
    <>
      <WorktreeCheckpointsButton
        workspaceId={session.workspaceId}
        worktree={managedWorktree}
        worktreeLabel={branchName ?? worktreeLabel}
        api={checkpointsApi}
        onCheckpointsChanged={setWorktreeCheckpoints}
        onRestored={() => void loadCheckpoints()}
      />
      {headerActions}
    </>
  ) : (
    headerActions
  );
  const resolvedWorkspaceLabel = workspaceLabel?.trim() || fallbackWorkspaceLabel(session);
  const effectiveVoiceStatus = ownVoicePort !== undefined ? (voiceConversation?.status ?? null) : probedVoiceStatus;
  const resolvedHostStt = useMemo<HostSttOption | null>(() => {
    if (hostStt !== null) return hostStt;
    if (!voicePort || effectiveVoiceStatus?.available !== true) return null;
    const contextTerms = [resolvedWorkspaceLabel, worktreeLabel, branchName, title];
    return {
      port: voicePort,
      enabled: true,
      transcribe: (wav, vocab) =>
        voicePort.transcribe(wav, {
          vocabulary: mergeContextVocabulary(vocab, contextTerms),
        }),
    };
  }, [branchName, effectiveVoiceStatus?.available, hostStt, resolvedWorkspaceLabel, title, voicePort, worktreeLabel]);

  useEffect(() => {
    if (!visible || !paneActive) return;
    const onToggleDictation = (event: Event) => {
      const detail = (event as CustomEvent<ToggleChatDictationDetail>).detail;
      if (!detail || detail.sessionId !== session.id) return;
      paneRef.current?.querySelector<HTMLButtonElement>('[data-testid="dictation-mic-button"]')?.click();
    };
    window.addEventListener(TOGGLE_CHAT_DICTATION_EVENT, onToggleDictation);
    return () => window.removeEventListener(TOGGLE_CHAT_DICTATION_EVENT, onToggleDictation);
  }, [paneActive, session.id, visible]);
  // The composer's prompt recall (t3code composerPromptHistory) recalls what THIS lane sent,
  // newest last: the user turns of the transcript, deduplicated in order.
  const sentPrompts = useMemo(() => {
    const seen = new Set<string>();
    const prompts: string[] = [];
    for (const message of lane.messages) {
      if (message.role !== "user" || message.pending || message.id.startsWith("pending-")) continue;
      const text = message.content.trim();
      if (!text || seen.has(text)) continue;
      seen.add(text);
      prompts.push(text);
    }
    return prompts;
  }, [lane.messages]);

  const derivedControls = useMemo(
    () =>
      composerControlsFromCapabilities(lane.composerCapabilities, {
        onControlChange: (controlId, valueId, apply) =>
          lane.applyControl({ controlId, valueId, label: valueId, apply }),
        files: lane.searchWorkspaceFiles,
        threads: [{ id: session.id, kind: "thread", label: title ?? session.cwd }],
      }),
    [lane.applyControl, lane.composerCapabilities, lane.searchWorkspaceFiles, session.cwd, session.id, title],
  );

  // An answer set is staged only where the lane has a staging route at all: without one the
  // card must keep hiding its attach control, not offer a button that can only fail.
  const answerFiles = fileStaging === undefined ? undefined : lane.attachAnswerFiles;

  // The pane's own identity, the same key the remote surface uses as `chatTargetKey`: prompt ids
  // are content hashes, so without it the same question asked in two panes would share one
  // answer set. Null before the lane has a target, and then the card keys per upload callback.
  const answerScope = lane.target === null ? null : referenceTargetKey(lane.target);
  // A file refusal that names the owning host is shown in the host banner, not twice.
  const attachError = lane.attachError !== null && chatHostRefusalOf(lane.attachError) === null
    ? lane.attachError.message
    : null;

  const lost = lane.hostRefusal !== null || lane.warnings.includes(DESKTOP_CHAT_REFRESH_FAILED);
  useEffect(() => onReconnecting?.(lost), [lost, onReconnecting]);
  const hostRefusal = onReconnecting ? null : lane.hostRefusal;
  const warnings = onReconnecting ? lane.warnings.filter((warning) => warning !== DESKTOP_CHAT_REFRESH_FAILED) : lane.warnings;

  // A host that refuses the very first read leaves nothing to chat in: the pane shows the refusal
  // alone (with Retry / View terminal) rather than an empty transcript and a composer under it.
  const refusedBeforeHistory = hostRefusal !== null && !lane.historyLoaded;

  // The pane's requests resolved: the answer sets staged under it belong to a question the
  // thread has moved past, so they are pruned rather than kept for a card that will not return.
  useEffect(() => {
    if (answerScope === null || lane.prompt !== null) return;
    referenceAnswerAttachmentStore.clearScope(answerScope);
  }, [answerScope, lane.prompt]);

  const promptCard =
    lane.prompt !== null && lane.screenRevision !== null ? (
      <ReferencePromptCard
        key={lane.promptGeneration}
        prompt={lane.prompt}
        screenRevision={lane.screenRevision}
        typedAnswer={lane.typedAnswer}
        error={lane.promptError}
        onAnswer={lane.answerPrompt}
        onDismissAmbiguous={lane.dismissAmbiguousPrompt}
        onPromptChanged={lane.onPromptChanged}
        onAnswered={(toMessageBox) => {
          lane.clearTypedAnswer();
          if (toMessageBox) composerRef.current?.focus();
        }}
        onTypedAnswerDone={lane.clearTypedAnswer}
        onOpenTerminal={onViewTerminal}
        {...answerAttachSeam(answerFiles, answerScope)}
      />
    ) : null;

  return (
    <div
      ref={paneRef}
      data-testid="desktop-chat-pane"
      data-session-id={session.id}
      data-exited={lane.exited ? "true" : "false"}
      hidden={!visible}
      className={className ?? "flex h-full min-h-0 w-full flex-col"}
    >
      {/* DesktopReferenceChatKind currently omits file staging; show attach only when a caller supplies fileStaging. */}
      {hostRefusal !== null ? (
        <ChatHostRefusalBanner
          refusal={hostRefusal}
          onRetry={() => void lane.retryHost()}
          onRestart={onRestartPane}
          onShowTerminal={onViewTerminal}
          onOpenMachineSettings={onOpenMachineSettings}
        />
      ) : null}
      {refusedBeforeHistory ? null : (
        <div className="min-h-0 flex-1">
          <MobileChatWorkspace
            active={paneActive}
            showAttachments={fileStaging !== undefined}
            stagedFiles={lane.stagedFiles}
            onAttachFiles={(files) => void lane.attachFiles(files)}
            onRemoveStagedFile={(attachmentId) => void lane.removeStagedFile(attachmentId)}
            attachmentPreviewUrl={lane.attachmentPreviewUrl}
            attaching={lane.attaching}
            attachError={attachError}
            headerTitle={title ?? "Chat"}
            headerActions={effectiveHeaderActions}
            headerSubtitle={session.cwd}
            headerBranch={branchName}
            headerPr={prBadge}
            workspaceLabel={resolvedWorkspaceLabel}
            worktreeLabel={worktreeLabel}
            onOpenTerminal={onViewTerminal}
            agentType={session.agentType ?? null}
            continuationOffers={continuationOffers}
            onContinueInNewPane={onContinueInNewPane}
            continuationHeld={continuationHeld}
            harnessChoices={harnessChoices}
            messages={decoratedMessages}
            banner={banner}
            emptyState={emptyState}
            decisionCards={decisionCards}
            readOnlyTranscript={readOnly}
            warnings={warnings}
            isRunning={lane.isRunning}
            activityState={lane.isRunning && lane.prompt === null ? "thinking" : "idle"}
            onSendMessage={handleSendWithDesignContext}
            composerCardHeader={designChipsHeader}
            voiceConversation={ownVoicePort !== undefined ? voiceConversation : undefined}
            onStopExecution={() => void lane.stop()}
            queuedMessages={lane.queuedMessages}
            onQueueMessage={lane.queueMessage}
            onSteerMessage={lane.steerMessage}
            onCancelQueued={lane.cancelQueued}
            onEditQueued={lane.editQueued}
            onSendQueuedNow={lane.sendQueuedNow}
            onRetryQueued={lane.retryQueued}
            onInterruptQueued={lane.interruptQueued}
            pageDisclosure={lane.pageDisclosure}
            hasOlderPage={lane.hasOlderPage}
            loadedOlder={lane.loadedOlder}
            olderState={lane.olderState}
            onLoadOlder={() => void lane.loadOlder()}
            draft={lane.draft}
            onDraftChange={lane.setDraft}
            draftUnsaved={lane.draftUnsaved}
            promptCard={promptCard}
            composerHandleRef={composerRef}
            composerSettings={composerSettings}
            composerWarning={lane.composerWarning}
            composerWarningAction={lane.composerWarningAction}
            composerPlaceholder={lane.composerPlaceholder}
            composerCapabilities={derivedControls.capabilities}
            onApplyControl={lane.applyControl}
            controlNotice={lane.controlNotice}
            chipSources={derivedControls.chipSources}
            permissionControl={derivedControls.permissionControl}
            executionModeControl={derivedControls.executionModeControl}
            thinkingControl={derivedControls.thinkingControl}
            onInterrupt={() => void lane.stop()}
            sentPrompts={sentPrompts}
            referenceContext={lane.referenceContext}
            toolCallVisibility={toolCallVisibility}
            announceLevel={announceLevel}
            onSaveImage={onSaveImage ?? imageActions.onSaveImage}
            onCopyImage={onCopyImage ?? imageActions.onCopyImage}
            onOpenFile={onOpenFile}
            onOpenExternal={onOpenExternal}
            hostStt={resolvedHostStt}
            disabled={lane.exited || lane.target === null}
            dictationFence={session.id}
            dictationSuspended={!visible || !paneActive}
          />
        </div>
      )}
    </div>
  );
}
