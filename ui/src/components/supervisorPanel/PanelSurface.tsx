import { useMemo, useState } from 'react';

import { cn } from '../../lib/cn';
import type { PanelActionResult, PanelActions } from '../../lib/supervisorPanel/actions';
import type { PanelSnapshot, SessionHealth, SessionRef } from '../../lib/supervisorPanel/contract';
import { buildPrLaneView, prChecksByNumber, type WorktreeOnBranch } from '../../lib/supervisorPanel/prLane';
import type { SessionTriageApi, SessionTriagePort } from '../../lib/supervisorPanel/usePanelAttention';
import { useDesktopSecretRequest } from './DesktopSecretRequest';
import type { PrLane } from '../../lib/supervisorPanel/contract';
import type { LegacyGoal } from '../../lib/supervisorPanel/legacyGoals';
import {
  buildPanelView,
  type ActionView,
  type SessionGlyph,
} from '../../lib/supervisorPanel/model';
import { ActionLog } from './ActionLog';
import { BlockerSummary } from './BlockerSummary';
import { Composer } from './Composer';
import type { VoiceConversationProps } from '../supervisor/VoiceConversationButton';
import { LiveDecision } from './LiveDecision';
import { RulesLine } from './RulesLine';
import { HandlingRow, SessionRow, triageControlsFor } from './Rows';
import { PrSection } from './PrSection';
import { SetupCard } from './SetupCard';
import { StatusLine } from './StatusLine';
import { TranscriptSection } from './TranscriptSection';
import type { TranscriptSource } from '../../lib/supervisorPanel/useTranscript';
import { toComposerResult } from './composerResult';
import { SUPERVISOR_COPY, undoneNotice } from './copy';
import { FeedbackLine, useSupervisorControls } from './controls';
import { clockTime, elapsedLabel } from '../../lib/supervisorPanel/timeFormat';
import { sessionTriageChips } from '../../lib/supervisorPanel/triageChips';
import { needsYouCount as countNeedsYou } from '../../lib/supervisorPanel/model';
import type { ActionLogLine, GlyphState, MentionOption } from './types';

export type PanelSurfaceProps = {
  snapshot: PanelSnapshot;
  actions: PanelActions;
  /** True on the phone: 44px targets and rem text. */
  touch?: boolean;
  nowMs: number;
  /** Latest health per session; a fresh `failed` report gives that row the Failed glyph. */
  health?: ReadonlyMap<SessionRef, SessionHealth>;
  /** Legacy supervisor goals by session (D14): shown on the row, paused from its menu. */
  goals?: ReadonlyMap<SessionRef, LegacyGoal>;
  /** What setup names: "this computer" unless the host's label is known. */
  computerLabel?: string;
  /**
   * Omit the composer (the phone pins its own below the scroller). The rules line's "Change"
   * then hands its starter text to `onComposerText` instead of seeding an inline composer.
   */
  hideComposer?: boolean;
  onComposerText?: (text: string) => void;
  /** Free-form voice for the supervisor conversation; absent hides the talk button. */
  voiceConversation?: VoiceConversationProps;
  /** The stored owner/supervisor conversation; omitted, the panel shows no conversation. */
  transcript?: Pick<TranscriptSource, 'messages' | 'exportFile'>;
  /** The hub's pull-request lane; omitted, the panel shows no Pull requests section. */
  prLane?: PrLane | null;
  /**
   * The worktrees the panel can hand a PR to, already read by the host. A PR whose head branch
   * no worktree holds shows its refusal instead of spawning into a checkout that lacks it.
   */
  worktrees?: readonly WorktreeOnBranch[];
  /** Done / Snooze / Undo on each session row; omitted, rows offer no triage. */
  triage?: SessionTriageApi | null;
  /** Answers an `inboxSecret` decision with a sealed secret; omitted, it draws as an option card. */
  secretPort?: SessionTriagePort | null;
  /** The last view read, shown while it cannot be acted on: every control but the Sessions list is disabled. */
  readOnly?: boolean;
};

const SESSION_GLYPH: Record<SessionGlyph, GlyphState> = {
  needsYou: 'needs',
  failed: 'failed',
  unread: 'done',
  working: 'working',
  idle: 'idle',
};

/** Local wall-clock time in the owner's locale, never UTC. */
export const localTimeLabel = clockTime;

/** One supervisor action as a timeline line, aged against `nowMs`. Shared by every surface. */
export function logLine(entry: ActionView, nowMs: number): ActionLogLine {
  const age = nowMs - entry.createdAtMs;
  return {
    id: entry.id,
    kind: entry.kind,
    summary: entry.summary,
    timeLabel: localTimeLabel(entry.createdAtMs),
    ageLabel: age < 60_000 ? 'just now' : `${elapsedLabel(age)} ago`,
    basis: entry.basis,
    unverified: entry.unverified,
    undoable: entry.undoable,
  };
}

/** "2 decisions for you. The rest is running." -> headline + detail. */
function splitStatus(statusLine: string): { headline: string; detail?: string } {
  const split = statusLine.indexOf('. ');
  return split < 0 ? { headline: statusLine } : { headline: statusLine.slice(0, split + 1), detail: statusLine.slice(split + 2) };
}

/** A visible section title, so each list says what it is (the region keeps its short name). */
function SectionHeading({ title, count, touch }: { title: string; count: number; touch?: boolean }) {
  return (
    <h2 className={cn('flex items-baseline gap-1.5 font-medium text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
      <span className="flex-1">{title}</span>
      <span className="tabular-nums">{count}</span>
    </h2>
  );
}

function SetupSection({ actions, touch, computerLabel }: Pick<PanelSurfaceProps, 'actions' | 'touch' | 'computerLabel'>) {
  const { turnOn, setupPending, setupError } = useSupervisorControls(actions, false);
  return (
    <SetupCard
      touch={touch}
      computer={computerLabel ?? 'this computer'}
      blocked={actions.turnOnBlocked}
      onTurnOn={() => void turnOn()}
      pending={setupPending}
      error={setupError}
    />
  );
}

/**
 * The supervisor panel, composed once for both surfaces: the desktop sidebar renders it as is
 * and the phone renders it with `touch`. All content comes from `buildPanelView`; all writes go
 * through `actions`, and a refused write shows its message where the user acted.
 */
// A read-only view (a standby whose holder is out of reach) disables every control at once; the
// Sessions section stays live so this computer's terminals can still be opened.
const READ_ONLY_GROUP = 'm-0 flex min-w-0 flex-col gap-4 border-0 p-0';

export function PanelSurface({ snapshot, actions, touch, nowMs, health, goals, computerLabel, hideComposer, onComposerText, voiceConversation, transcript, prLane, worktrees, triage, secretPort, readOnly = false }: PanelSurfaceProps) {
  const view = useMemo(() => buildPanelView(snapshot, { nowMs, health }), [snapshot, nowMs, health]);
  const prView = useMemo(
    () => (prLane ? buildPrLaneView(prLane, worktrees ?? []) : null),
    [prLane, worktrees],
  );
  const prChecks = useMemo(() => (prLane ? prChecksByNumber(prLane) : undefined), [prLane]);
  const secretRequestFor = useDesktopSecretRequest(snapshot, secretPort);
  const controls = useSupervisorControls(actions, view.paused);
  const { feedback } = controls;
  const [pausingLanes, setPausingLanes] = useState<ReadonlySet<string>>(() => new Set());
  const [seed, setSeed] = useState<{ text: string; nonce: number } | null>(null);
  const titleOf = useMemo(() => new Map(snapshot.sessions.map((s) => [s.sessionRef, s])), [snapshot.sessions]);
  const mentions: MentionOption[] = useMemo(
    () => snapshot.sessions.map((s) => ({ sessionRef: s.sessionRef, title: s.title, computer: s.hostLabel })),
    [snapshot.sessions],
  );

  if (view.setupRequired) {
    return <SetupSection actions={actions} touch={touch} computerLabel={computerLabel} />;
  }

  const report = (call: Promise<PanelActionResult>, notice?: string) => feedback.report(call, notice);
  const { headline, detail } = splitStatus(view.statusLine);
  const toggleLane = async (goal: LegacyGoal) => {
    if (pausingLanes.has(goal.laneKey)) return;
    setPausingLanes((current) => new Set(current).add(goal.laneKey));
    await report(actions.setLanePaused(goal.laneKey, !goal.paused));
    setPausingLanes((current) => {
      const next = new Set(current);
      next.delete(goal.laneKey);
      return next;
    });
  };
  // A waiting or failed session is the owner's work: it sits with the decisions under "Needs you",
  // not among the running sessions where the headline's count could not be traced to a row.
  const waitingRows = view.sessions.filter((row) => row.waiting);
  const otherRows = view.sessions.filter((row) => !row.waiting);
  const needsYouCount = countNeedsYou(view);
  // Failed, decision and waiting sessions are already listed under Needs you; the summary on top
  // only adds what no section shows: a working session whose screen went silent.
  const silentBlockers = view.blockers.filter((line) => line.kind === 'stalled');
  const sessionRow = (row: (typeof view.sessions)[number]) => {
    const goal = goals?.get(row.sessionRef);
    const session = titleOf.get(row.sessionRef);
    const chips = session ? sessionTriageChips(session, nowMs) : null;
    const held = chips?.heldDraft;
    const draftRequestId = held?.draftRequestId;
    return (
      <SessionRow
        key={row.sessionRef}
        touch={touch}
        title={row.title}
        // The reason is the row's second line on desktop and phone alike; the wait age follows it.
        detail={row.reason ? (row.age ? `${row.reason} · ${row.age}` : row.reason) : (row.age ?? row.why)}
        computer={row.hostLabel}
        state={SESSION_GLYPH[row.glyph]}
        onOpen={() => actions.openSession(row.sessionRef)}
        triage={triage && session ? triageControlsFor(triage, session) : undefined}
        snoozedLabel={chips?.snoozedLabel}
        delivery={chips?.delivery}
        heldDraft={
          held
            ? {
                unknown: held.unknown,
                onClear: triage && draftRequestId ? () => void triage.clearUnknownDraft(row.sessionRef, draftRequestId) : undefined,
              }
            : undefined
        }
        goal={
          goal
            ? {
                text: goal.text,
                paused: goal.paused,
                pending: pausingLanes.has(goal.laneKey) || readOnly,
                onTogglePaused: () => void toggleLane(goal),
              }
            : undefined
        }
      />
    );
  };

  return (
    <div data-testid="supervisor-panel-surface" className="flex flex-col gap-4">
      <fieldset disabled={readOnly} className={READ_ONLY_GROUP}>
      <StatusLine
        touch={touch}
        summary={view.paused ? 'Paused · nothing is answered or retried' : view.headerLine}
        headline={headline}
        detail={detail}
        // A blocked row the hub has not escalated still needs the owner: never an all-clear.
        clear={view.decisions.length === 0 && view.waitingCount === 0}
        paused={view.paused}
        pausing={controls.pausing}
        onTogglePause={() => void controls.togglePause()}
      />
      <BlockerSummary blockers={silentBlockers} onOpen={actions.openSession} touch={touch} />
      <FeedbackLine feedback={feedback} touch={touch} />
      {needsYouCount > 0 ? (
        <section aria-label="Needs you" className="flex flex-col gap-3">
          <SectionHeading title={SUPERVISOR_COPY.needsYou} count={needsYouCount} touch={touch} />
          {view.decisions.map((decision) => (
            <LiveDecision
              key={decision.sessionRef}
              decision={decision}
              actions={actions}
              touch={touch}
              renderSecretRequest={secretRequestFor(decision)}
            />
          ))}
          {waitingRows.length > 0 ? <div className="flex flex-col gap-1">{waitingRows.map(sessionRow)}</div> : null}
        </section>
      ) : null}
      {view.handling.length > 0 ? (
        <section aria-label={SUPERVISOR_COPY.inProgress} className="flex flex-col gap-1">
          <SectionHeading title={SUPERVISOR_COPY.inProgress} count={view.handling.length} touch={touch} />
          {view.handling.map((entry) => {
            const ref = entry.sessionRef;
            const session = ref ? titleOf.get(ref) : undefined;
            return (
              <HandlingRow
                key={entry.id}
                touch={touch}
                title={session?.title ?? entry.summary}
                detail={entry.summary}
                computer={session?.hostLabel}
                onOpen={() => {
                  if (ref) actions.openSession(ref);
                }}
                onStop={ref ? () => actions.stop(ref) : undefined}
                feedback={feedback}
              />
            );
          })}
        </section>
      ) : null}
      </fieldset>
      {otherRows.length > 0 ? (
        <section aria-label="Sessions" className="flex flex-col gap-1">
          <SectionHeading title="Sessions" count={otherRows.length} touch={touch} />
          {otherRows.map(sessionRow)}
        </section>
      ) : null}
      {view.unsupervisedHosts ? <p className="text-xs text-muted-foreground">{view.unsupervisedHosts}</p> : null}
      <fieldset disabled={readOnly} className={READ_ONLY_GROUP}>
      {prView ? <PrSection view={prView} actions={actions} touch={touch} checks={prChecks} status={prLane?.status} /> : null}
      {view.log.total > 0 ? (
        <ActionLog
          touch={touch}
          entries={view.log.all.map((entry) => logLine(entry, nowMs))}
          onUndo={(id) => {
            const entry = view.log.all.find((line) => line.id === id);
            void report(actions.undo(id), entry ? undoneNotice(entry.summary) : undefined);
          }}
        />
      ) : null}
      {transcript && transcript.messages.length > 0 ? (
        <TranscriptSection touch={touch} messages={transcript.messages} onExport={transcript.exportFile} />
      ) : null}
      <RulesLine
        touch={touch}
        text={view.rulesLine}
        onChange={() => {
          const text = 'Change the rules: ';
          if (hideComposer) onComposerText?.(text);
          else setSeed({ text, nonce: (seed?.nonce ?? 0) + 1 });
        }}
      />
      {hideComposer ? null : (
        <Composer
          touch={touch}
          sessions={mentions}
          seed={seed}
          voiceConversation={voiceConversation}
          onSend={async (text, refs) => toComposerResult(await actions.converse(text, refs))}
        />
      )}
      </fieldset>
    </div>
  );
}
