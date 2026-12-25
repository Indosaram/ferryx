// The wide remote's Supervisor tab: when supervisor chat is available and the hub is set up,
// renders the unified desktop-density PhoneChatPanel with pending decisions docked in
// DockedDecisionShelf (no duplicate legacy Composer or TranscriptSection above it). When setup is
// required or no chat source is wired, falls back cleanly to PanelSurface (which draws SetupCard).
import { useEffect, useMemo, type ReactNode } from "react";

import type { ChatFeedEntry } from "../../components/supervisorChat/SupervisorChatSurface";
import { ActionLog, LogLine } from "../../components/supervisorPanel/ActionLog";
import { SUPERVISOR_COPY } from "../../components/supervisorPanel/copy";
import { LiveDecision } from "../../components/supervisorPanel/LiveDecision";
import { OrchestrationPanel } from "../../components/supervisorPanel/OrchestrationPanel";
import { logLine, PanelSurface } from "../../components/supervisorPanel/PanelSurface";
import { StatusGlyph } from "../../components/supervisorPanel/StatusGlyph";
import { SupervisorEvent } from "../../components/supervisorPanel/SupervisorEvent";
import { activeRuleCount, SupervisorRulesList } from "../../components/supervisorPanel/SupervisorRulesList";
import { TranscriptSection } from "../../components/supervisorPanel/TranscriptSection";
import { cn } from "../../lib/cn";
import { DEFAULT_BOT_ID } from "../../lib/supervisorBots";
import { setSupervisorDecisions } from "../../lib/supervisorMoodStore";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import { buildPanelView } from "../../lib/supervisorPanel/model";
import type { TranscriptSource } from "../../lib/supervisorPanel/useTranscript";
import type { HubMessenger } from "../../lib/supervisorModel";
import type { UnifiedSupervisorClient } from "../../lib/unifiedSupervisor";
import type { DecisionShelfItem } from "../chat/DockedDecisionShelf";
import { PhoneChatPanel, type PhoneChatInputs } from "../supervisorChat/PhoneChatPanel";
import { panelErrorText } from "./PhoneSupervisorHome";
import type { PanelState } from "./usePhonePanel";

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
  } | null;
  /** Supervisor chat on the account's machines; omitted, no chat panel. */
  readonly chat?: PhoneChatInputs | null;
  /** A chat deep link's thread, opened in the chat panel. */
  readonly chatThreadId?: string | null;
  /** True when device access is revoked; forwarded to PhoneChatPanel to wipe persisted drafts. */
  readonly revoked?: boolean;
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
  revoked = false,
}: WidePanelProps) {
  const view = useMemo(
    () => (state.kind === "ready" ? buildPanelView(state.snapshot, { nowMs: now }) : null),
    [state, now],
  );
  const moodBotId = chat?.botId ?? DEFAULT_BOT_ID;
  useEffect(() => {
    setSupervisorDecisions(moodBotId, view?.decisions.length ?? 0, view?.handling.length ?? 0);
  }, [moodBotId, view?.decisions.length, view?.handling.length]);
  const useChat = Boolean(state.kind === "ready" && chat && view && !state.snapshot.setupRequired);
  const parts = orchestration ? <OrchestrationPanel surface="phone" client={orchestration.client} changed={orchestration.changed} messengers={orchestration.messengers} /> : null;

  let body: ReactNode;
  if (state.kind !== "ready") {
    body = (
      <p data-testid="wide-panel-status" role={state.kind === "error" ? "alert" : "status"} className="text-muted-foreground">
        {state.kind === "error" ? panelErrorText(state) : "Checking your computers…"}
      </p>
    );
  } else if (useChat && chat && view) {
    const decisionItems: DecisionShelfItem[] = view.decisions.map((decision) => ({
      id: `decision:${decision.promptId}`,
      label: decision.sessionTitle
        ? `${decision.sessionTitle}${decision.hostLabel ? ` · ${decision.hostLabel}` : ""}`
        : "Needs your answer",
      tone: decision.blocking ? "danger" : "warning",
      kind: decision.origin === "inboxAsk" || decision.origin === "inboxSecret" ? "question" : "approval",
      content: <LiveDecision decision={decision} actions={actions} showShortcuts />,
    }));
    const feed: ChatFeedEntry[] = [
      ...view.handling.map((entry) => ({
        key: "handling:" + entry.id,
        atMs: entry.createdAtMs,
        open: true,
        node: (
          <SupervisorEvent label="working on it" atMs={entry.createdAtMs}>
            <div data-testid="handling-row" className="flex items-center gap-2.5 rounded-xl border border-chat-border bg-chat-surface-raised px-3.5 py-2.5">
              <StatusGlyph state="working" />
              <span className="min-w-0 flex-1 text-[13px] text-chat-foreground">{entry.summary}</span>
            </div>
          </SupervisorEvent>
        ),
      })),
      ...view.log.all.map((entry) => ({
        key: "log:" + entry.id,
        atMs: entry.createdAtMs,
        node: (
          <SupervisorEvent compact>
            <ol className="flex flex-col">
              <LogLine line={logLine(entry, now)} onUndo={(id) => void actions.undo(id)} />
            </ol>
          </SupervisorEvent>
        ),
      })),
    ];
    const rulesOnCount = activeRuleCount(state.snapshot.rules);
    const wideActivityContent = (
      <>
        {parts}
        <ActionLog
          entries={view.log.all.map((entry) => logLine(entry, now))}
          onUndo={(id) => void actions.undo(id)}
        />
        <section aria-label={SUPERVISOR_COPY.rules} className="flex flex-col gap-2">
          <div className="flex items-center justify-between px-0.5 text-xs font-medium uppercase tracking-wide text-muted-foreground">
            <span>{SUPERVISOR_COPY.rules}</span>
            <span className="tabular-nums">{rulesOnCount} on</span>
          </div>
          <SupervisorRulesList rules={state.snapshot.rules} onChangeRule={(instruction) => actions.converse(instruction, [])} />
        </section>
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
        activityContent={wideActivityContent}
        revoked={revoked}
        nowMs={now}
        fill
      />
    );
  } else {
    body = (
      <>
        <PanelSurface
          snapshot={state.snapshot}
          actions={actions}
          nowMs={now}
          computerLabel={computerLabel}
          transcript={transcript}
        />
        {state.snapshot.setupRequired ? null : parts}
      </>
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
