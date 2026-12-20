/**
 * `StructuredChatPane` (lane G7): the structured agent session drawn with `MobileChatWorkspace`.
 *
 * Every prop the workspace takes comes from `useStructuredChat` or from the caller's own chrome.
 * Nothing here reaches past the workspace's existing props: an affordance that would need a new
 * prop is listed in the lane's GAPS instead of being bolted on with a cast.
 *
 * Gap lane chat-gaps-20261126 wires the verbs the workspace already had props for but no caller
 * supplied: rewind (undo a turn, edit from here), `/clear` and `/compact` as visible controls,
 * the held-queue Resume button, history paging, the revert-files choice, and queued-row editing.
 * Each affordance is drawn only when the lane can honour it, so nothing here is a control that
 * can only fail (t3code composer.md:191-194, 283-293).
 */
import React, { useCallback, useMemo, useState } from "react";
import { MobileChatWorkspace } from "../MobileChatWorkspace";
import { ReferencePromptCard } from "../ReferencePromptCard";
import { ExtensionUiCard } from "./ExtensionUiCard";
import { StructuredSessionActionsMenu } from "./StructuredSessionActionsMenu";
import { StructuredContextUsagePill } from "./StructuredContextUsagePill";
import type { DecisionShelfItem } from "../DockedDecisionShelf";
import { ExtensionStatusStrip } from "./ExtensionStatusStrip";
import { MediaPartView } from "./MediaPartView";
import { SessionTreeDrawer } from "./SessionTreeDrawer";
import type { MobileChatComposerHandle } from "../MobileChatComposer";
import type { FollowUpMessage } from "../referenceFollowUp";
import type { AnnounceLevel } from "../messages/announcer";
import type { ToolCallVisibility } from "../../../lib/paneChatPreferences";
import { useStructuredChat, type UseStructuredChatArgs } from "../../../lib/structuredChat";
import { structuredChatUsage } from "../../../lib/structuredChatParts";
import { chatHostRefusalOf } from "../../../lib/chatHostRefusal";
import { ChatHostRefusalBanner } from "../ChatHostRefusalBanner";

/**
 * A structured session has no gateway owner/epoch pair: it is addressed by `sessionId` alone,
 * so a queued row carries this marker instead of borrowing another surface's authority. The
 * workspace only reads `id`, `text` and `phase`; the fence fields exist to satisfy the type.
 */
const STRUCTURED_QUEUE_OWNER = "structured";

export interface StructuredChatPaneProps extends UseStructuredChatArgs {
  readonly workspaceLabel?: string;
  readonly showHeader?: boolean;
  readonly onBack?: () => void;
  readonly headerTitle?: string;
  readonly headerSubtitle?: string;
  readonly className?: string;
  readonly composerHandleRef?: React.MutableRefObject<MobileChatComposerHandle | null>;
  readonly composerPlaceholder?: string;
  readonly harnessTrigger?: React.ReactNode;
  readonly minimalEmptyState?: boolean;
  /** Pane chat preferences (t3code Settings -> Chat), forwarded to the renderer that applies them. */
  readonly toolCallVisibility?: ToolCallVisibility;
  readonly announceLevel?: AnnounceLevel;
  /** Whether this pane is the one the user is looking at; window-scoped keys answer only here. */
  readonly active?: boolean;
  /** Switches the pane to its terminal; offered beside a paired owner's named refusal. */
  readonly onShowTerminal?: () => void;
  /** Pane-level controls drawn in the chat header before the session's ⋯ menu. */
  readonly headerAccessories?: React.ReactNode;
}

/** How many turns one Undo press takes back: the reference's rollback unit is a turn. */
const UNDO_TURNS = 1;

/** The two delivery modes every agent that advertises `queueModes` accepts. */

export const StructuredChatPane: React.FC<StructuredChatPaneProps> = ({
  workspaceLabel,
  showHeader,
  onBack,
  headerTitle,
  headerSubtitle,
  className,
  composerHandleRef,
  composerPlaceholder,
  harnessTrigger,
  minimalEmptyState,
  toolCallVisibility,
  announceLevel,
  active,
  onShowTerminal,
  headerAccessories,
  ...laneArgs
}) => {
  const chat = useStructuredChat(laneArgs);
  const hostRefusal = chatHostRefusalOf(chat.lastFailure);
  const [drawerOpen, setDrawerOpen] = useState(false);

  const queued: readonly FollowUpMessage[] = chat.queuedMessages.map((row) => ({
    id: row.id,
    text: row.text,
    ownerId: STRUCTURED_QUEUE_OWNER,
    epoch: STRUCTURED_QUEUE_OWNER,
    phase: "queued",
    requestId: null,
  }));

  // `rollback` and `editFrom` are provider verbs: without `Capabilities.rollback` the agent cannot
  // rewind at all, so neither control is drawn (the same rule referenceTypes.ts:302 states for
  // every other advertised capability).
  const canRewind = chat.capabilities?.rollback === true;

  const undoLastTurn = useCallback(() => {
    void chat.rollbackTurns(UNDO_TURNS, false);
  }, [chat]);

  // composer.md:191-194: "Revert files too" restores the workspace checkpoint and "also undoes
  // edits you made yourself"; it is offered only where the agent advertises it.
  const revertFilesToo = useCallback(() => {
    void chat.rollbackTurns(UNDO_TURNS, true);
  }, [chat]);

  const editFrom = useCallback(
    (seq: number) => {
      void chat.editFrom(seq);
    },
    [chat],
  );

  // composer.md:308-315: `/compact` and `/clear` are ordinary composer commands; a visible
  // control is the same command without having to remember its spelling. `/compact` is drawn only
  // when the agent advertises it, because the lane answers a typed one with a typed refusal.
  const compactOffered = chat.capabilities?.slashCommands.includes("/compact") === true;
  // A tree the agent cannot read is not a drawer: `treeNavigation` is the capability that makes
  // `get_tree` real, and every other control in the drawer acts on an entry id it hands out.
  const canNavigateTree = chat.capabilities?.treeNavigation === true;

  // An extension request is a question the agent is stopped on, so it is drawn as a card beside
  // the composer, where the reader is already typing. The lane filters out `set_editor_text`
  // (that one is a draft prefill, applied by the hook, not a card).
  const extensionCards = useMemo(
    (): DecisionShelfItem[] =>
      chat.extensionUiRequests.map((request) => ({
        id: `extension:${request.requestId}`,
        label: "The agent needs an answer",
        tone: "warning",
        content: (
          <ExtensionUiCard
            key={request.requestId}
            request={request}
            onAnswer={chat.answerExtensionUi}
            disabled={chat.sessionId === null}
          />
        ),
      })),
    [chat.answerExtensionUi, chat.extensionUiRequests, chat.sessionId],
  );

  // The workspace has no seam for a per-tool picture, so media the stream refers to is drawn in
  // one strip above the transcript: each item is its own lazy read of `media`, and the strip
  // draws nothing when the stream refers to none.
  const mediaStrip = useMemo(() => {
    if (chat.mediaRefs.length === 0) return null;
    return (
      <div data-testid="structured-media-strip" className="flex flex-wrap items-start gap-2 px-3 pt-2">
        {chat.mediaRefs.map((ref) => (
          <MediaPartView
            key={`${ref.toolCallId}:${ref.contentIndex}`}
            mediaRef={ref}
            blob={chat.media[`${ref.toolCallId}:${ref.contentIndex}`]}
            fetchMedia={chat.fetchMedia}
          />
        ))}
      </div>
    );
  }, [chat.fetchMedia, chat.media, chat.mediaRefs]);

  const usage = useMemo(() => structuredChatUsage(chat.parts), [chat.parts]);

  const sessionActions =
    chat.sessionId === null ? null : (
      <StructuredSessionActionsMenu
        running={chat.isRunning}
        canRewind={canRewind}
        rewindAvailable={chat.turnCount >= 1}
        revertFilesSupported={chat.revertFilesSupported}
        compactOffered={compactOffered}
        canNavigateTree={canNavigateTree}
        drawerOpen={drawerOpen}
        onUndo={undoLastTurn}
        onRevertFiles={revertFilesToo}
        onCompact={() => void chat.compact()}
        onToggleTree={() => setDrawerOpen((open) => !open)}
        onClear={() => void chat.clear()}
      />
    );

  const sentPrompts = useMemo(() => {
    const seen = new Set<string>();
    const prompts: string[] = [];
    for (const message of chat.messages) {
      if (message.role !== "user") continue;
      const text = message.content.trim();
      if (!text || seen.has(text)) continue;
      seen.add(text);
      prompts.push(text);
    }
    return prompts;
  }, [chat.messages]);

  const sendQueuedNow = useCallback(
    (id: string) => {
      const row = queued.find((item) => item.id === id);
      if (!row) return;
      chat.removeQueued(id);
      if (chat.isRunning) {
        void chat.steer(row.text);
      } else {
        chat.send(row.text);
      }
    },
    [chat, queued],
  );

  return (
    <div data-testid="structured-chat-pane" className="flex h-full w-full min-h-0">
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        {hostRefusal !== null ? (
          <ChatHostRefusalBanner
            refusal={hostRefusal}
            onRetry={() => void chat.refresh()}
            onShowTerminal={onShowTerminal}
          />
        ) : null}
        {/* The side channel is not part of the transcript: a status heartbeat landing after the
            final answer must not reopen the turn, so it is drawn above the stream. */}
        <ExtensionStatusStrip
          statuses={chat.extensionStatuses}
          widgets={chat.extensionWidgets}
          subagents={chat.subagentProgress}
          goals={chat.goals}
          placement="aboveEditor"
        />
        {mediaStrip}
        <div className="flex min-h-0 flex-1 flex-col">
          <MobileChatWorkspace
            active={active}
            messages={chat.messages}
            onSendMessage={chat.send}
            isRunning={chat.isRunning}
            activityState={chat.activityState}
            workspaceLabel={workspaceLabel}
            showHeader={showHeader}
            onBack={onBack}
            headerTitle={headerTitle}
            headerSubtitle={headerSubtitle}
            className={className}
            draft={chat.draft}
            onDraftChange={chat.setDraft}
            composerHandleRef={composerHandleRef}
            composerPlaceholder={composerPlaceholder}
            harnessTrigger={harnessTrigger}
            minimalEmptyState={minimalEmptyState}
            composerWarning={chat.composerWarning}
            /* A refused queued delivery is not silent: the lane keeps the row marked failed and offers
               Retry here; a stop's held queue offers Resume. */
            composerWarningAction={chat.composerWarningAction}
            /* `revertFilesNotice` is not a warning here: it never clears, and a message that cannot
               change is noise in a banner. It stays on the lane for callers that draw a control. */
            warnings={
              chat.sessionEndedNotice === null ? chat.warnings : [...chat.warnings, chat.sessionEndedNotice]
            }
            disabled={chat.sessionId === null}
            composerCapabilities={chat.composerCapabilities}
            onApplyControl={(change) => void chat.applyControl(change)}
            controlNotice={chat.controlNotice}
            /* Every picker the agent advertises is a composer pill; one it does not is null and
               therefore not drawn. */
            chipSources={chat.chipSources}
            permissionControl={chat.permissionControl ?? undefined}
            executionModeControl={chat.executionModeControl ?? undefined}
            agentControl={chat.agentControl ?? undefined}
            thinkingControl={chat.thinkingControl ?? undefined}
            fastModeControl={chat.fastModeControl ?? undefined}
            additionalDirsControl={chat.additionalDirsControl ?? undefined}
            queueModeControl={chat.queueModeControl ?? undefined}
            sentPrompts={sentPrompts}
            queuedMessages={queued}
            onCancelQueued={chat.removeQueued}
            onEditQueued={chat.editQueued}
            onSendQueuedNow={sendQueuedNow}
            onInterruptQueued={() => void chat.interrupt()}
            onQueueMessage={chat.send}
            onSteerMessage={(text) => void chat.steer(text)}
            onStopExecution={() => void chat.interrupt()}
            onInterrupt={() => void chat.interrupt()}
            /* The approval card is the card the reference chat already draws: one answer path serves
               both surfaces, because a card option index names the decision. */
            promptCard={
              chat.prompt === null ? null : (
                <ReferencePromptCard
                  key={chat.prompt.id}
                  prompt={chat.prompt}
                  screenRevision={chat.prompt.id}
                  onAnswer={(payload) => chat.answerPrompt(payload)}
                />
              )
            }
            hasOlderPage={chat.hasOlderPage}
            loadedOlder={chat.loadedOlder}
            olderState={chat.olderState}
            onLoadOlder={chat.loadOlder}
            /* t3code composer.md:191-193 "Edit from here": each user turn names the seq it rewinds to. */
            onEditFrom={canRewind ? editFrom : undefined}
            toolCallVisibility={toolCallVisibility}
            announceLevel={announceLevel}
            decisionCards={extensionCards}
            onOpenTerminal={onShowTerminal}
            headerActions={
              showHeader === false ? undefined : (
                <>
                  {headerAccessories}
                  <StructuredContextUsagePill usage={usage} />
                  {sessionActions}
                </>
              )
            }
            composerToolbar={
              showHeader === false && sessionActions !== null ? (
                <div data-testid="structured-lane-controls" className="mx-auto flex w-full max-w-[780px] justify-end px-4">
                  {sessionActions}
                </div>
              ) : undefined
            }
          />
        </div>
        {/* A provider that placed a widget `belowEditor` asked for it under the composer, which
            is the bottom of this column: the strip above the transcript filters it out, so it is
            drawn here instead of being dropped. */}
        <ExtensionStatusStrip
          statuses={[]}
          widgets={chat.extensionWidgets}
          subagents={[]}
          goals={[]}
          placement="belowEditor"
        />
      </div>
      {drawerOpen && canNavigateTree ? (
        <div data-testid="structured-tree-drawer-host" className="fixed inset-0 z-50 w-full bg-chat-surface sm:static sm:w-80 sm:shrink-0">
          <SessionTreeDrawer
            tree={chat.tree}
            capabilities={chat.capabilities}
            settings={chat.settings}
            stats={chat.stats}
            sessionName={chat.stats?.name ?? null}
            running={chat.isRunning}
            models={chat.capabilities?.models ?? []}
            onClose={() => setDrawerOpen(false)}
            fetchTree={chat.fetchTree}
            navigateTree={chat.navigateTree}
            fork={chat.fork}
            cloneSession={chat.cloneSession}
            renameSession={chat.renameSession}
            editMessage={chat.editMessage}
            fetchStats={chat.fetchStats}
            reloadSession={chat.reloadSession}
            clearQueue={chat.clearQueue}
            setSettings={chat.setSettings}
            setModelPreferences={chat.setModelPreferences}
            compact={chat.compact}
          />
        </div>
      ) : null}
    </div>
  );
};
