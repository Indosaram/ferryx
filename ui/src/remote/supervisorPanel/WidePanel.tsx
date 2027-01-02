// The wide remote's Supervisor tab: when supervisor chat is available and the hub is set up,
// renders the unified desktop-density PhoneChatPanel with pending decisions docked in
// DockedDecisionShelf (no duplicate legacy Composer or TranscriptSection above it). When setup is
// required or no chat source is wired, falls back cleanly to PanelSurface (which draws SetupCard).
import { Pause, Play } from "lucide-react";
import { useEffect, useMemo, type ReactNode } from "react";

import type { ChatFeedEntry } from "../../components/supervisorChat/SupervisorChatSurface";
import { ActionLog, LogLine } from "../../components/supervisorPanel/ActionLog";
import { BlockerSummary } from "../../components/supervisorPanel/BlockerSummary";
import { HandlingFeedCard, PausedNotice, SessionFeedCard, UnsupervisedNotice } from "../../components/supervisorPanel/ChatFeedCards";
import { StopFeedback, useStopReasonActions } from "../../components/supervisorPanel/StopReasonLine";
import { SupervisorReconnecting } from "../../components/supervisorPanel/SupervisorReconnecting";
import { FeedbackLine, useSupervisorControls } from "../../components/supervisorPanel/controls";
import { SUPERVISOR_COPY, undoneNotice } from "../../components/supervisorPanel/copy";
import { LiveDecision } from "../../components/supervisorPanel/LiveDecision";
import { OrchestrationPanel } from "../../components/supervisorPanel/OrchestrationPanel";
import { logLine, PanelSurface } from "../../components/supervisorPanel/PanelSurface";
import { SupervisorEvent } from "../../components/supervisorPanel/SupervisorEvent";
import { activeRuleCount, SupervisorRulesList } from "../../components/supervisorPanel/SupervisorRulesList";
import { TranscriptSection } from "../../components/supervisorPanel/TranscriptSection";
import { cn } from "../../lib/cn";
import { DEFAULT_BOT_ID } from "../../lib/supervisorBots";
import { setSupervisorDecisions } from "../../lib/supervisorMoodStore";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import { describeGoalBlock } from "../../lib/supervisorPanel/goalBlocks";
import { buildPanelView } from "../../lib/supervisorPanel/model";
import type { TranscriptSource } from "../../lib/supervisorPanel/useTranscript";
import type { HubMessenger } from "../../lib/supervisorModel";
import type { UnifiedGoal, UnifiedSupervisorClient } from "../../lib/unifiedSupervisor";
import type { DecisionShelfItem } from "../chat/DockedDecisionShelf";
import { PhoneChatPanel, type PhoneChatInputs } from "../supervisorChat/PhoneChatPanel";
import { StoppedWorkRow } from "./StoppedWorkRow";
import type { PanelState } from "./usePhonePanel";

import { tr } from "../../mail/app/i18n/language";
export type WidePanelProps = {
  readonly state: PanelState;
  readonly now: number;
  readonly actions: PanelActions;
  /** The computer the setup card names. */
  readonly computerLabel?: string;
  readonly transcript?: TranscriptSource;
  /** The bot switcher, shown first. */
  readonly switcher?: ReactNode;
  /** Supervisor lease cards (standby computers, lease warnings), shown above the panel. */
  readonly lease?: ReactNode;
  /** The shown host's client for parts and limits; omitted while it cannot be reached. */
  readonly orchestration?: {
    readonly client: UnifiedSupervisorClient;
    readonly changed: unknown;
    readonly messengers?: readonly HubMessenger[];
    readonly goals?: readonly UnifiedGoal[];
  } | null;
  /** Supervisor chat on the account's machines; omitted, no chat panel. */
  readonly chat?: PhoneChatInputs | null;
  /** A chat deep link's thread, opened in the chat panel. */
  readonly chatThreadId?: string | null;
  /** Project-decision switches and automations of the panel host, shown with the rules. */
  readonly settings?: ReactNode;
};

export function WidePanel({
  state,
  now,
  actions,
  computerLabel,
  transcript,
  switcher,
  lease,
  orchestration,
  chat,
  chatThreadId,
  settings,
}: WidePanelProps) {
  const view = useMemo(
    () => (state.kind === "ready" ? buildPanelView(state.snapshot, { nowMs: now }) : null),
    [state, now],
  );
  const moodBotId = chat?.botId ?? DEFAULT_BOT_ID;
  useEffect(() => {
    setSupervisorDecisions(moodBotId, view?.decisions.length ?? 0, view?.handling.length ?? 0);
  }, [moodBotId, view?.decisions.length, view?.handling.length]);
  const { feedback, pausing, togglePause } = useSupervisorControls(actions, view?.paused ?? false);
  const useChat = Boolean(state.kind === "ready" && chat && view && !state.snapshot.setupRequired);
  const parts = orchestration ? <OrchestrationPanel surface="phone" converse={actions.converse} client={orchestration.client} changed={orchestration.changed} goals={orchestration.goals} messengers={orchestration.messengers} /> : null;
  const stopActions = useStopReasonActions(
    orchestration?.client,
    "phone",
    orchestration?.goals,
    actions.converse,
  );
  const stoppedWork = (state.kind === "ready" ? (state.snapshot.work ?? []) : []).filter(
    (item) => describeGoalBlock(item.blocks) !== null,
  );
  const stopped =
    stoppedWork.length > 0 ? (
      <section aria-label={SUPERVISOR_COPY.work} className="flex flex-col gap-2">
        <div className="flex items-center justify-between px-0.5 text-xs font-medium uppercase tracking-wide text-muted-foreground">
          <span>{SUPERVISOR_COPY.work}</span>
          <span className="tabular-nums">{stoppedWork.length}</span>
        </div>
        <StopFeedback actions={stopActions} />
        <div className="divide-y divide-chat-border/50 overflow-hidden rounded-xl bg-chat-surface-raised">
          {stoppedWork.map((item) => (
            <StoppedWorkRow key={item.goalId} item={item} actions={stopActions} />
          ))}
        </div>
      </section>
    ) : null;

  let body: ReactNode;
  if (state.kind === "reconnecting") {
    body = <SupervisorReconnecting fill error={state.error} onOpenMachines={null} />;
  } else if (state.kind !== "ready") {
    body = (
      <p data-testid="wide-panel-status" role="status" className="text-muted-foreground">
        {state.kind === "unhosted" ? state.message : "Checking your computers…"}
      </p>
    );
  } else if (useChat && chat && view) {
    const decisionItems: DecisionShelfItem[] = view.decisions.map((decision) => ({
      id: `decision:${decision.promptId}`,
      label: decision.sessionTitle
        ? `${decision.sessionTitle}${decision.hostLabel ? ` · ${decision.hostLabel}` : ""}`
        : tr("Needs your answer", "답변 필요"),
      tone: decision.blocking ? "danger" : "warning",
      kind: decision.origin === "inboxAsk" || decision.origin === "inboxSecret" ? "question" : "approval",
      content: <LiveDecision decision={decision} actions={actions} showShortcuts />,
    }));
    const undo = (id: number) => {
      const entry = view.log.all.find((line) => line.id === id);
      void feedback.report(actions.undo(id), entry ? undoneNotice(entry.summary) : undefined);
    };
    const feed: ChatFeedEntry[] = [
      ...view.sessions
        .filter((row) => row.waiting)
        .map((row) => ({
          key: "session:" + row.sessionRef,
          atMs: row.changedAtMs,
          open: true,
          node: (
            <SupervisorEvent label={row.glyph === "failed" ? "stopped" : "waiting"} tone="warning" atMs={row.changedAtMs}>
              <SessionFeedCard row={row} onOpen={() => actions.openSession(row.sessionRef)} />
            </SupervisorEvent>
          ),
        })),
      ...view.handling.map((entry) => {
        const ref = entry.sessionRef;
        return {
          key: "handling:" + entry.id,
          atMs: entry.createdAtMs,
          open: true,
          node: (
            <SupervisorEvent label="working on it" atMs={entry.createdAtMs}>
              <HandlingFeedCard
                entry={entry}
                title={state.snapshot.sessions.find((row) => row.sessionRef === ref)?.title}
                onStop={ref ? () => actions.stop(ref) : undefined}
                feedback={feedback}
              />
            </SupervisorEvent>
          ),
        };
      }),
      ...view.log.all.map((entry) => ({
        key: "log:" + entry.id,
        atMs: entry.createdAtMs,
        node: (
          <SupervisorEvent compact>
            <ol className="flex flex-col">
              <LogLine line={logLine(entry, now)} onUndo={undo} />
            </ol>
          </SupervisorEvent>
        ),
      })),
    ];
    const rulesOnCount = activeRuleCount(state.snapshot.rules);
    const wideActivityContent = (
      <>
        {stopped}
        {parts}
        <ActionLog
          entries={view.log.all.map((entry) => logLine(entry, now))}
          onUndo={undo}
        />
        <section aria-label={SUPERVISOR_COPY.rules} className="flex flex-col gap-2">
          <div className="flex items-center justify-between px-0.5 text-xs font-medium uppercase tracking-wide text-muted-foreground">
            <span>{SUPERVISOR_COPY.rules}</span>
            <span className="tabular-nums">{rulesOnCount} on</span>
          </div>
          <SupervisorRulesList rules={state.snapshot.rules} onChangeRule={(instruction) => actions.converse(instruction, [])} />
        </section>
        {settings}
        {transcript && transcript.messages.length > 0 ? (
          <TranscriptSection messages={transcript.messages} onExport={transcript.exportFile} />
        ) : null}
      </>
    );
    body = (
      <PhoneChatPanel
        chat={chat}
        threadId={chatThreadId}
        variant="wide"
        decisionItems={decisionItems}
        feed={feed}
        banner={
          <>
            <FeedbackLine feedback={feedback} />
            {view.paused ? <PausedNotice disabled={pausing} onResume={() => void togglePause()} /> : null}
            {view.unsupervisedHosts ? <UnsupervisedNotice text={view.unsupervisedHosts} /> : null}
            <BlockerSummary blockers={view.blockers.filter((line) => line.kind === "stalled")} onOpen={actions.openSession} />
          </>
        }
        menuItems={[
          {
            label: view.paused ? SUPERVISOR_COPY.resume : SUPERVISOR_COPY.pause,
            icon: view.paused ? <Play aria-hidden className="size-3.5" /> : <Pause aria-hidden className="size-3.5" />,
            disabled: pausing,
            onSelect: () => void togglePause(),
          },
        ]}
        activityContent={wideActivityContent}
        fill
      />
    );
  } else {
    body = (
      <div className="flex min-w-0 flex-col gap-3">
        <PanelSurface
          snapshot={state.snapshot}
          actions={actions}
          nowMs={now}
          computerLabel={computerLabel}
          transcript={transcript}
        />
        {state.snapshot.setupRequired ? null : stopped}
        {state.snapshot.setupRequired ? null : parts}
        {state.snapshot.setupRequired ? null : settings}
      </div>
    );
  }

  if (!lease && !switcher) return body;
  return (
    <div className={cn("flex flex-col gap-3", useChat && "min-h-0 flex-1")}>
      {switcher ? <div className="flex min-w-0 shrink-0">{switcher}</div> : null}
      {lease}
      {body}
    </div>
  );
}
