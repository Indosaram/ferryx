import { Ellipsis, PanelLeftClose, PanelLeftOpen, Pause, Play, RotateCw, X } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import type { ProjectMemoryActions } from "../../lib/projectMemory";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import { buildAllSessionsList, type SessionFilter, type UnifiedSessionItem } from "../../lib/supervisorPanel/allSessions";
import type { PanelSnapshot, PrLane, WorkOrigin } from "../../lib/supervisorPanel/contract";
import { buildPanelView, needsYouCount, type DecisionView } from "../../lib/supervisorPanel/model";
import { buildPrLaneView, prChecksByNumber, type WorktreeOnBranch } from "../../lib/supervisorPanel/prLane";
import type { SessionTriageApi, SessionTriagePort } from "../../lib/supervisorPanel/usePanelAttention";
import { elapsedLabel } from "../../lib/supervisorPanel/timeFormat";
import { sessionTriageChips, type SessionTriageChips } from "../../lib/supervisorPanel/triageChips";
import type { TranscriptSource } from "../../lib/supervisorPanel/useTranscript";
import type { SupervisorRunState, UnifiedSupervisorClient, UnifiedSupervisorView } from "../../lib/unifiedSupervisor";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { ProjectMemorySwitches } from "../supervisor/ProjectMemorySwitches";
import { SupervisorChatSurface } from "../supervisorChat/SupervisorChatSurface";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import { SupervisorCallButton } from "../supervisor/SupervisorCallButton";
import type { VoiceConversationProps } from "../supervisor/VoiceConversationButton";
import { Button } from "../ui/button";
import { ActionLog } from "./ActionLog";
import { BlockerSummary } from "./BlockerSummary";
import { Composer } from "./Composer";
import { toComposerResult } from "./composerResult";
import { SUPERVISOR_COPY, supervisorSummary, undoneNotice } from "./copy";
import { FeedbackLine, OverflowMenu, StopControl, useSupervisorControls, type MenuItem } from "./controls";
import { useDesktopSecretRequest } from "./DesktopSecretRequest";
import { LiveDecision } from "./LiveDecision";
import { logLine } from "./PanelSurface";
import { PrSection } from "./PrSection";
import { DeliveryPill, HeldDraftIndicator, SnoozedPill, triageControlsFor, triageMenuItems, type HeldDraftControls } from "./Rows";
import { SetupCard } from "./SetupCard";
import { StatusGlyph } from "./StatusGlyph";
import { activeRuleCount, SupervisorRulesList } from "./SupervisorRulesList";
import { TranscriptSection } from "./TranscriptSection";
import type { GlyphState } from "./types";

const WORK_GLYPH: Record<SupervisorRunState, GlyphState> = {
  ready: "working",
  dispatching: "working",
  running: "working",
  waiting_children: "working",
  waiting_event: "working",
  verifying: "working",
  awaiting_owner: "needs",
  delivery_uncertain: "needs",
  paused: "idle",
  degraded: "failed",
  completed: "done",
  cancelled: "idle",
};

const WORK_STATE_LABEL: Record<SupervisorRunState, string> = {
  ready: "Queued",
  dispatching: "Starting",
  running: "Running",
  waiting_children: "Waiting on child goals",
  waiting_event: "Waiting on an event",
  verifying: "Checking",
  awaiting_owner: "Needs you",
  delivery_uncertain: "Delivery uncertain",
  paused: "Paused",
  degraded: "Degraded",
  completed: "Done",
  cancelled: "Cancelled",
};

const WORK_ORIGIN_LABEL: Record<WorkOrigin, string> = {
  owner: "You",
  cron: "Cron",
  system: "Hub",
};

/** Below this width the right column folds under the main one. */
const FOLD_RIGHT_PX = 1180;
/** Below this width the session list starts hidden (the header button brings it back). */
const FOLD_LEFT_PX = 860;

// One type scale for the workspace: 13px for what a row is, 12px (xs) for everything about it.
const PRIMARY = "text-[13px]";
const SECONDARY = "text-xs";
const SECTION_HEADING = "flex items-center justify-between px-0.5 text-xs font-medium uppercase tracking-wide text-muted-foreground";
/** One read-only group of panel controls; laid out as the column it sits in. */
const PANEL_FIELDSET = "m-0 flex min-w-0 flex-col gap-4 border-0 p-0";
/** Why chat cannot start a thread while the view is read-only (the holder is out of reach). */
const CHAT_HOLDER_AWAY = "The supervisor's computer is unreachable, so new threads can't start. Messages in open threads are queued and delivered when it returns.";

/** How long an answered question stays as a confirmation, then how long it takes to fade out. */
const CONFIRM_HOLD_MS = 1600;
const CONFIRM_EXIT_MS = 150;

interface AnsweredDecision {
  readonly promptId: string;
  readonly sessionTitle: string;
  readonly label: string;
}

function prefersReducedMotion(): boolean {
  return typeof window.matchMedia === "function" && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
}

/**
 * A question the owner just answered, once the hub has dropped it: a short confirmation in its
 * place, then a 150ms fade and scale out (never a height change). Reduced motion removes it
 * without a transition.
 */
function ConfirmedDecision({ entry, onDone }: { entry: AnsweredDecision; onDone: () => void }) {
  const [leaving, setLeaving] = useState(false);
  const done = useRef(onDone);
  done.current = onDone;
  useEffect(() => {
    const hold = window.setTimeout(() => {
      if (prefersReducedMotion()) done.current();
      else setLeaving(true);
    }, CONFIRM_HOLD_MS);
    return () => window.clearTimeout(hold);
  }, []);
  useEffect(() => {
    if (!leaving) return;
    const exit = window.setTimeout(() => done.current(), CONFIRM_EXIT_MS);
    return () => window.clearTimeout(exit);
  }, [leaving]);
  return (
    <div
      role="status"
      data-testid="decision-confirmed"
      className={cn(
        "flex items-center gap-2.5 rounded-xl border border-border bg-card px-3.5 py-3 transition-[opacity,transform] duration-150 ease-in motion-reduce:transition-none",
        leaving && "scale-[0.97] opacity-0",
      )}
    >
      <StatusGlyph state="done" />
      <p className={cn("min-w-0 flex-1 truncate text-muted-foreground", PRIMARY)}>
        <span className="font-medium text-foreground">{`Answered ${entry.sessionTitle}`}</span>
        {entry.label ? ` · ${entry.label}` : ""}
      </p>
    </div>
  );
}

export interface SupervisorConnection {
  /** When the panel last heard from the supervisor; null before the first read. */
  readonly updatedAtMs: number | null;
  /** The last read failed: what is on screen may be old. */
  readonly error: string | null;
  readonly onRetry?: () => void;
}

export interface DesktopSupervisorWorkspaceProps {
  readonly snapshot: PanelSnapshot | null;
  readonly actions: PanelActions;
  readonly nowMs: number;
  readonly computerLabel?: string;
  readonly lease?: ReactNode;
  readonly standby?: ReactNode;
  readonly prLane?: PrLane | null;
  readonly worktrees?: readonly WorktreeOnBranch[];
  readonly projectMemory?: ProjectMemoryActions;
  readonly call?: {
    readonly view: UnifiedSupervisorView | null;
    readonly client: UnifiedSupervisorClient | null;
    readonly projectId: string | null;
    readonly port?: (() => VoiceCallPort) | null;
  };
  /** The stored owner/supervisor conversation; omitted, no Conversation section. */
  readonly transcript?: Pick<TranscriptSource, "messages" | "exportFile">;
  /** Free-form voice inside the composer; absent hides the talk button. */
  readonly voiceConversation?: VoiceConversationProps;
  readonly connection?: SupervisorConnection;
  readonly trafficLightClearancePx?: number;
  /** Done / Snooze / Undo on waiting sessions and the selected one; omitted, none is offered. */
  readonly triage?: SessionTriageApi | null;
  /** Answers an `inboxSecret` decision with a sealed secret; omitted, it draws as an option card. */
  readonly secretPort?: SessionTriagePort | null;
  /** Under the header in every state: whose supervisor this is (a standby showing the holder's). */
  readonly holder?: ReactNode;
  /** Extra overflow items, offered even before the panel is read (Move here, Adopt). */
  readonly menuItems?: readonly MenuItem[];
  /** The view is the last one read and cannot be acted on now; the holder banner says why. */
  readonly readOnly?: boolean;
  /** False while the workspace is hidden: its window-level shortcuts stand down. */
  readonly visible?: boolean;
  /** Supervisor chat through this computer's daemon; omitted, no chat section. */
  readonly chat?: {
    readonly client: SupervisorChatClient;
    /** Set while the holder is unreachable: new threads are disabled with this reason. */
    readonly holderUnavailableReason?: string | null;
  } | null;
}

function useElementWidth<T extends HTMLElement>() {
  const ref = useRef<T>(null);
  const [width, setWidth] = useState<number | null>(null);
  useEffect(() => {
    const element = ref.current;
    if (!element || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver((entries) => {
      const next = entries[0]?.contentRect.width;
      if (typeof next === "number") setWidth(next);
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  return { ref, width };
}

function connectionLabel(connection: SupervisorConnection | undefined, nowMs: number): string | null {
  if (!connection) return null;
  if (connection.error) return "Can't reach the supervisor";
  if (connection.updatedAtMs === null) return null;
  const age = nowMs - connection.updatedAtMs;
  return age < 60_000 ? "Updated just now" : `Updated ${elapsedLabel(age)} ago`;
}

export function DesktopSupervisorWorkspace({
  snapshot,
  actions,
  nowMs,
  computerLabel,
  lease,
  standby,
  prLane,
  worktrees,
  projectMemory,
  call,
  transcript,
  voiceConversation,
  connection,
  trafficLightClearancePx = 0,
  triage,
  secretPort,
  holder,
  menuItems = [],
  readOnly = false,
  visible = true,
  chat,
}: DesktopSupervisorWorkspaceProps) {
  const [filter, setFilter] = useState<SessionFilter>("all");
  const [selectedRef, setSelectedRef] = useState<string | null>(null);
  const { ref: rootRef, width } = useElementWidth<HTMLDivElement>();
  const narrow = width !== null && width < FOLD_LEFT_PX;
  const foldRight = width !== null && width < FOLD_RIGHT_PX;
  // null follows the width; a press on the toggle (or Mod+\) pins the owner's choice.
  const [listPinned, setListPinned] = useState<boolean | null>(null);
  const listOpen = listPinned ?? !narrow;

  const view = useMemo(() => (snapshot ? buildPanelView(snapshot, { nowMs }) : null), [snapshot, nowMs]);
  const controls = useSupervisorControls(actions, view?.paused ?? false);
  const { feedback } = controls;
  const allSessions = useMemo(
    () => (snapshot && view ? buildAllSessionsList(snapshot, view, nowMs) : []),
    [snapshot, view, nowMs],
  );
  const prView = useMemo(
    () => (prLane ? buildPrLaneView(prLane, worktrees ?? []) : null),
    [prLane, worktrees],
  );
  const prChecks = useMemo(() => (prLane ? prChecksByNumber(prLane) : undefined), [prLane]);
  const secretRequestFor = useDesktopSecretRequest(snapshot, secretPort);
  const sessionByRef = useMemo(
    () => new Map((snapshot?.sessions ?? []).map((session) => [session.sessionRef, session] as const)),
    [snapshot],
  );
  const triageItemsFor = (sessionRef: string) => {
    const session = triage ? sessionByRef.get(sessionRef) : undefined;
    return triage && session ? triageMenuItems(triageControlsFor(triage, session)) : [];
  };
  const [answered, setAnswered] = useState<readonly AnsweredDecision[]>([]);
  // The answer route is unchanged; an accepted answer is only remembered for its confirmation.
  const confirmingActions = (decision: DecisionView): PanelActions => ({
    ...actions,
    answer: async (target, optionIndex) => {
      const result = await actions.answer(target, optionIndex);
      if (result.ok) {
        const label = decision.options.find((option) => option.index === optionIndex)?.label ?? "";
        const entry = { promptId: decision.promptId, sessionTitle: decision.sessionTitle, label };
        setAnswered((list) => [...list.filter((item) => item.promptId !== entry.promptId), entry]);
      }
      return result;
    },
  });
  const dismissAnswered = (promptId: string) => setAnswered((list) => list.filter((item) => item.promptId !== promptId));
  const confirmed = view ? answered.filter((item) => !view.decisions.some((d) => d.promptId === item.promptId)) : [];
  const chipsFor = (sessionRef: string): SessionTriageChips | null => {
    const session = sessionByRef.get(sessionRef);
    return session ? sessionTriageChips(session, nowMs) : null;
  };
  const heldDraftControlsFor = (sessionRef: string, chips: SessionTriageChips | null): HeldDraftControls | null => {
    const held = chips?.heldDraft;
    if (!held) return null;
    const draftRequestId = held.draftRequestId;
    return {
      unknown: held.unknown,
      onClear: triage && draftRequestId ? () => void triage.clearUnknownDraft(sessionRef, draftRequestId) : undefined,
    };
  };
  const chipLine = (chips: SessionTriageChips | null) =>
    chips && (chips.snoozedLabel || chips.delivery) ? (
      <span className="mt-0.5 flex flex-wrap gap-1">
        {chips.snoozedLabel ? <SnoozedPill label={chips.snoozedLabel} /> : null}
        {chips.delivery ? <DeliveryPill delivery={chips.delivery} /> : null}
      </span>
    ) : null;
  const mentions = useMemo(
    () => (snapshot?.sessions ?? []).map((s) => ({ sessionRef: s.sessionRef, title: s.title, computer: s.hostLabel })),
    [snapshot],
  );

  useEffect(() => {
    if (!visible) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.code !== "Backslash" || event.altKey || event.shiftKey) return;
      if (!(event.metaKey || event.ctrlKey)) return;
      event.preventDefault();
      setListPinned((pinned) => !(pinned ?? !narrow));
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [narrow, visible]);

  const waitingSessions = allSessions.filter((s) => s.bucket === "waiting");
  const runningSessions = allSessions.filter((s) => s.bucket === "running");
  const finishedSessions = allSessions.filter((s) => s.bucket === "finished");
  const rulesOnCount = snapshot ? activeRuleCount(snapshot.rules) : 0;
  // An older hub sends no work list: the section stays out.
  const work = snapshot?.work ?? [];
  const detailRef = useRef<HTMLElement>(null);
  const selected = selectedRef ? allSessions.find((s) => s.sessionRef === selectedRef) ?? null : null;
  const selectedSessionRef = selected?.sessionRef ?? null;
  useEffect(() => {
    if (!selectedSessionRef) return;
    detailRef.current?.focus();
  }, [selectedSessionRef]);
  const summaryLine = supervisorSummary(view, allSessions.length);
  const status = connectionLabel(connection, nowMs);
  const ready = Boolean(snapshot && view && !snapshot.setupRequired);

  const callConverse = (text: string) =>
    actions.converse(text, []).then((result) => (result.ok && result.reply ? result.reply.text : ""));

  const renderListRow = (item: UnifiedSessionItem) => {
    const isSelected = item.sessionRef === selectedRef;
    const chips = chipsFor(item.sessionRef);
    const heldDraft = heldDraftControlsFor(item.sessionRef, chips);
    const button = (
      <button
        key={item.sessionRef}
        type="button"
        data-testid="session-row"
        data-state={item.glyph}
        aria-current={isSelected ? "true" : undefined}
        title="Show details · double-click to open the terminal"
        onClick={() => setSelectedRef(isSelected ? null : item.sessionRef)}
        onDoubleClick={() => actions.openSession(item.sessionRef)}
        className={cn(
          "flex min-h-9 w-full items-center gap-2 rounded-md px-2.5 py-1 text-left transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          isSelected && "bg-worktree-sidebar-accent",
        )}
      >
        <StatusGlyph state={item.glyph} />
        <span className="min-w-0 flex-1">
          <span className={cn("block truncate font-medium text-foreground", PRIMARY)}>{item.title}</span>
          <span className={cn("block truncate text-muted-foreground", SECONDARY)}>{item.detail}</span>
          {chipLine(chips)}
        </span>
        {item.statusLabel ? (
          <span className={cn("shrink-0 font-medium", SECONDARY, item.retrying ? "text-status-working" : "text-status-warning")}>
            {item.statusLabel}
          </span>
        ) : null}
      </button>
    );
    if (!heldDraft) return button;
    return (
      <div key={item.sessionRef} className="flex flex-col gap-1">
        {button}
        <HeldDraftIndicator heldDraft={heldDraft} />
      </div>
    );
  };

  const listGroup = (label: string, items: UnifiedSessionItem[]) =>
    items.length > 0 ? (
      <section aria-label={label} className="mb-2">
        <div className="flex items-center justify-between px-2 py-1 text-xs font-medium text-muted-foreground">
          <span>{label}</span>
          <span className="tabular-nums">{items.length}</span>
        </div>
        <div className="flex flex-col gap-0.5">{items.map(renderListRow)}</div>
      </section>
    ) : null;

  const selectedDecision = selected && view ? view.decisions.find((d) => d.sessionRef === selected.sessionRef) ?? null : null;
  const selectedHandling = selected && view ? view.handling.find((h) => h.sessionRef === selected.sessionRef) ?? null : null;

  const sideSections =
    snapshot && view ? (
      <>
        <ActionLog
          entries={view.log.all.map((entry) => logLine(entry, nowMs))}
          onUndo={(id) => {
            const entry = view.log.all.find((line) => line.id === id);
            void feedback.report(actions.undo(id), entry ? undoneNotice(entry.summary) : undefined);
          }}
        />

        {transcript && transcript.messages.length > 0 ? (
          <TranscriptSection messages={transcript.messages} onExport={transcript.exportFile} />
        ) : null}

        <section aria-label={SUPERVISOR_COPY.rules} className="flex flex-col gap-2">
          <div className={SECTION_HEADING}>
            <span>{SUPERVISOR_COPY.rules}</span>
            <span className="tabular-nums">{rulesOnCount} on</span>
          </div>
          <SupervisorRulesList rules={snapshot.rules} onChangeRule={(instruction) => actions.converse(instruction, [])} />
        </section>

        {projectMemory ? <ProjectMemorySwitches actions={projectMemory} /> : null}
      </>
    ) : null;

  return (
    <div
      ref={rootRef}
      data-testid="desktop-supervisor-workspace"
      data-fold-right={foldRight ? "true" : "false"}
      className="flex h-full min-h-0 min-w-0 flex-1 overflow-hidden bg-background text-foreground"
    >
      {listOpen ? (
        <aside
          aria-label={SUPERVISOR_COPY.allSessions}
          data-testid="supervisor-session-list"
          className="flex w-[256px] shrink-0 flex-col border-r border-border bg-worktree-sidebar"
        >
          <div
            data-tauri-drag-region="true"
            className="flex h-11 shrink-0 items-center pr-2.5"
            style={{ paddingLeft: `${trafficLightClearancePx + 16}px` }}
          >
            <span className="text-sm font-semibold text-foreground">{SUPERVISOR_COPY.allSessions}</span>
          </div>

          <div className="flex gap-1 px-2.5 pb-2 pt-0.5" role="tablist" aria-label="Filter sessions">
            {(
              [
                ["all", `All ${allSessions.length}`],
                ["waiting", `Waiting ${waitingSessions.length}`],
                ["running", `Running ${runningSessions.length}`],
              ] as const
            ).map(([key, label]) => (
              <button
                key={key}
                type="button"
                role="tab"
                aria-selected={filter === key}
                onClick={() => setFilter(key)}
                className={cn(
                  "inline-flex h-6 items-center rounded-md px-2 text-xs transition-colors",
                  filter === key ? "bg-accent font-medium text-foreground" : "bg-card/60 text-muted-foreground hover:text-foreground",
                )}
              >
                {label}
              </button>
            ))}
          </div>

          <div className="min-h-0 flex-1 overflow-y-auto px-2 pb-3 scrollbar-sleek">
            {filter === "all" || filter === "waiting" ? listGroup(SUPERVISOR_COPY.waitingForYou, waitingSessions) : null}
            {filter === "all" || filter === "running" ? listGroup(SUPERVISOR_COPY.running, runningSessions) : null}
            {filter === "all" ? listGroup(SUPERVISOR_COPY.finished, finishedSessions) : null}
            {allSessions.length === 0 && ready ? (
              <p className="px-2.5 py-4 text-xs text-muted-foreground">{SUPERVISOR_COPY.noSessions}</p>
            ) : null}
          </div>
        </aside>
      ) : null}

      <section className="flex min-h-0 min-w-0 flex-1 flex-col">
        <header
          data-tauri-drag-region="true"
          data-testid="supervisor-status-line"
          className="flex h-11 shrink-0 items-center gap-2.5 border-b border-border pr-5"
          style={{ paddingLeft: listOpen ? "12px" : `${trafficLightClearancePx + 12}px` }}
        >
          <button
            type="button"
            aria-label={listOpen ? "Hide the session list" : "Show the session list"}
            aria-keyshortcuts="Meta+\ Control+\"
            aria-expanded={listOpen}
            title={listOpen ? "Hide the session list (⌘\\)" : "Show the session list (⌘\\)"}
            onClick={() => setListPinned(!listOpen)}
            className="grid size-7 shrink-0 place-items-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            {listOpen ? <PanelLeftClose aria-hidden className="size-4" /> : <PanelLeftOpen aria-hidden className="size-4" />}
          </button>
          <h1 className="text-sm font-semibold text-foreground">{SUPERVISOR_COPY.title}</h1>
          <span className="min-w-0 truncate text-xs text-muted-foreground">{summaryLine}</span>
          {status ? (
            <span
              data-testid="supervisor-connection"
              data-state={connection?.error ? "error" : "live"}
              className={cn("flex shrink-0 items-center gap-1.5 text-xs", connection?.error ? "text-status-warning" : "text-muted-foreground")}
            >
              <span aria-hidden className={cn("size-1.5 rounded-full", connection?.error ? "bg-status-warning" : "bg-status-success")} />
              {status}
              {connection?.error && connection.onRetry ? (
                <button
                  type="button"
                  onClick={connection.onRetry}
                  className="inline-flex h-6 items-center gap-1 rounded-md px-1.5 font-medium text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <RotateCw aria-hidden className="size-3" />
                  {SUPERVISOR_COPY.tryAgain}
                </button>
              ) : null}
            </span>
          ) : null}
          {(ready && view) || menuItems.length > 0 ? (
            <div className="ml-auto flex items-center gap-1.5">
              {ready && view && !readOnly ? (
                <SupervisorCallButton
                  variant="pill"
                  view={call?.view ?? null}
                  client={call?.client ?? null}
                  projectId={call?.projectId ?? null}
                  port={call?.port !== undefined ? call.port : call?.client ? undefined : null}
                  onConverse={callConverse}
                />
              ) : null}
              <OverflowMenu
                label="More supervisor actions"
                trigger={<Ellipsis aria-hidden className="size-4" />}
                items={[
                  ...(ready && view
                    ? [
                        {
                          label: view.paused ? SUPERVISOR_COPY.resume : SUPERVISOR_COPY.pause,
                          icon: view.paused ? <Play aria-hidden className="size-3.5" /> : <Pause aria-hidden className="size-3.5" />,
                          disabled: controls.pausing || readOnly,
                          onSelect: () => void controls.togglePause(),
                        },
                      ]
                    : []),
                  ...menuItems,
                ]}
              />
            </div>
          ) : null}
        </header>

        {holder}

        {standby ? (
          <div className="flex-1 overflow-y-auto p-6 scrollbar-sleek">
            <div className="max-w-lg">{standby}</div>
          </div>
        ) : !snapshot || !view ? (
          connection?.error ? (
            <div className="flex flex-1 flex-col items-center justify-center gap-3 text-center" role="alert">
              <p className="text-sm text-foreground">{connection.error}</p>
              {connection.onRetry ? (
                <button
                  type="button"
                  onClick={connection.onRetry}
                  className="inline-flex h-8 items-center gap-1.5 rounded-md bg-primary px-3 text-xs font-semibold text-primary-foreground hover:bg-primary/90"
                >
                  <RotateCw aria-hidden className="size-3.5" />
                  {SUPERVISOR_COPY.tryAgain}
                </button>
              ) : null}
            </div>
          ) : (
            <div data-testid="supervisor-loading" role="status" aria-label={SUPERVISOR_COPY.loading} className="flex flex-1 flex-col gap-3 px-5 py-4">
              {[0, 1, 2].map((i) => (
                <div key={i} className="h-20 animate-pulse rounded-xl bg-card motion-reduce:animate-none" />
              ))}
            </div>
          )
        ) : view.setupRequired ? (
          <div className="flex-1 overflow-y-auto p-6 scrollbar-sleek">
            <div className="max-w-md">
              <SetupCard
                computer={computerLabel ?? "this computer"}
                onTurnOn={() => void controls.turnOn()}
                pending={controls.setupPending}
                error={controls.setupError}
              />
            </div>
          </div>
        ) : (
          // A read-only view disables every control of the panel body at once (the session list
          // beside it still opens this computer's terminals), except chat: its sends queue in this
          // machine's outbox and memory stays local, so it keeps working while the holder is away.
          <div data-testid="supervisor-panel-body" data-readonly={readOnly ? "true" : "false"} className="flex min-h-0 min-w-0 flex-1">
            <div className={cn("flex min-h-0 min-w-0 flex-1 flex-col", !foldRight && "border-r border-border")}>
              <div className="flex min-h-0 flex-1 flex-col gap-4 px-5 py-4">
                <fieldset disabled={readOnly} className={PANEL_FIELDSET}>
                  {lease}
                  <FeedbackLine feedback={feedback} />
                  {view.paused ? (
                    <div className="flex items-center gap-3 rounded-xl border border-border bg-card px-3.5 py-2.5">
                      <Pause aria-hidden className="size-4 shrink-0 text-muted-foreground" />
                      <div className="min-w-0 flex-1">
                        <p className={cn("font-semibold text-foreground", PRIMARY)}>{SUPERVISOR_COPY.paused}</p>
                        <p className={cn("text-muted-foreground", SECONDARY)}>{SUPERVISOR_COPY.pausedDetail}</p>
                      </div>
                      <button
                        type="button"
                        disabled={controls.pausing}
                        onClick={() => void controls.togglePause()}
                        className="inline-flex h-7 items-center rounded-md bg-primary/15 px-3 text-xs font-semibold text-status-working disabled:opacity-50"
                      >
                        Resume
                      </button>
                    </div>
                  ) : null}

                  {selected ? (
                    <section
                      ref={detailRef}
                      role="region"
                      aria-label="Selected session"
                      tabIndex={-1}
                      data-testid="supervisor-session-detail"
                      className="flex flex-col gap-3 rounded-xl border border-border bg-card p-3.5 focus:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      <div className="flex items-start gap-2.5">
                        <StatusGlyph state={selected.glyph} className="mt-0.5" />
                        <div className="min-w-0 flex-1">
                          <p className={cn("truncate font-semibold text-foreground", PRIMARY)}>{selected.title}</p>
                          <p className={cn("truncate text-muted-foreground", SECONDARY)}>
                            {[selected.statusLabel, selected.detail].filter(Boolean).join(" · ")}
                          </p>
                        </div>
                        <button
                          type="button"
                          onClick={() => actions.openSession(selected.sessionRef)}
                          className="inline-flex h-7 shrink-0 items-center rounded-md bg-primary px-3 text-xs font-semibold text-primary-foreground hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                        >
                          {SUPERVISOR_COPY.openTerminal}
                        </button>
                        <OverflowMenu
                          label={`Actions for ${selected.title}`}
                          trigger={<Ellipsis aria-hidden className="size-4" />}
                          triggerClassName="min-h-7 min-w-7 rounded-md px-1.5"
                          items={triageItemsFor(selected.sessionRef)}
                        />
                        <button
                          type="button"
                          aria-label="Close session details"
                          onClick={() => setSelectedRef(null)}
                          className="grid size-7 shrink-0 place-items-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                        >
                          <X aria-hidden className="size-4" />
                        </button>
                      </div>
                      {selectedHandling ? (
                        <div className="flex items-center gap-2.5 rounded-lg bg-muted/50 px-3 py-2">
                          <StatusGlyph state="working" />
                          <span className={cn("min-w-0 flex-1 truncate text-muted-foreground", SECONDARY)}>{selectedHandling.summary}</span>
                          <StopControl title={selected.title} onStop={() => actions.stop(selected.sessionRef)} feedback={feedback} />
                        </div>
                      ) : null}
                      {selectedDecision ? (
                        <LiveDecision
                          decision={selectedDecision}
                          actions={actions}
                          showShortcuts
                          renderSecretRequest={secretRequestFor(selectedDecision)}
                        />
                      ) : null}
                      {!selectedDecision && !selectedHandling ? (
                        <p className={cn("text-muted-foreground", SECONDARY)}>Nothing is waiting on you here.</p>
                      ) : null}
                    </section>
                  ) : null}

                  <BlockerSummary
                    blockers={view.blockers.filter((line) => line.kind === "stalled")}
                    onOpen={(ref) => setSelectedRef(ref)}
                  />

                  <section aria-label={SUPERVISOR_COPY.needsYou} className="flex flex-col gap-3">
                    <div className={SECTION_HEADING}>
                      <span>{SUPERVISOR_COPY.needsYou}</span>
                      <span className="tabular-nums">{needsYouCount(view)}</span>
                    </div>
                    {view.decisions
                      // The selected session's question is shown in its details above, not twice.
                      .filter((decision) => decision.sessionRef !== selectedDecision?.sessionRef)
                      .map((decision) => (
                        <LiveDecision
                          key={decision.sessionRef}
                          decision={decision}
                          actions={confirmingActions(decision)}
                          showShortcuts
                          renderSecretRequest={secretRequestFor(decision)}
                        />
                      ))}
                    {confirmed.map((entry) => (
                      <ConfirmedDecision key={entry.promptId} entry={entry} onDone={() => dismissAnswered(entry.promptId)} />
                    ))}
                    {view.sessions
                      .filter((row) => row.glyph === "needsYou" || row.glyph === "failed")
                      .map((row) => {
                        const chips = chipsFor(row.sessionRef);
                        const heldDraft = heldDraftControlsFor(row.sessionRef, chips);
                        return (
                        <article
                          key={row.sessionRef}
                          data-testid="waiting-row"
                          aria-label={`${row.title} is waiting`}
                          className="flex flex-col gap-2.5 rounded-xl border border-border bg-card p-3.5"
                        >
                          <div className="flex items-center gap-1.5">
                            <StatusGlyph state={row.glyph === "failed" ? "failed" : "needs"} />
                            <p className={cn("min-w-0 flex-1 truncate font-medium text-foreground", SECONDARY)}>
                              {row.title}
                              {row.hostLabel ? <span className="font-normal text-muted-foreground">{` · ${row.hostLabel}`}</span> : null}
                            </p>
                            {row.age ? <span className={cn("shrink-0 tabular-nums text-muted-foreground", SECONDARY)}>{row.age}</span> : null}
                          </div>
                          {chipLine(chips)}
                          {heldDraft ? <HeldDraftIndicator heldDraft={heldDraft} /> : null}
                          {(row.reason ?? row.why) ? (
                            <p className={cn("leading-snug text-foreground", PRIMARY)}>{row.reason ?? row.why}</p>
                          ) : null}
                          <div className="flex items-center gap-2">
                            <Button
                              type="button"
                              size="sm"
                              aria-label={`Open ${row.title} terminal`}
                              onClick={() => actions.openSession(row.sessionRef)}
                              className="h-7 flex-1 font-semibold"
                            >
                              {SUPERVISOR_COPY.openTerminal}
                            </Button>
                            <OverflowMenu
                              label={`Actions for ${row.title}`}
                              trigger={<Ellipsis aria-hidden className="size-4" />}
                              triggerClassName="min-h-7 min-w-7 rounded-md px-1.5"
                              items={triageItemsFor(row.sessionRef)}
                            />
                          </div>
                        </article>
                        );
                      })}
                    {needsYouCount(view) === 0 && confirmed.length === 0 ? (
                      <div className="flex flex-col items-center gap-1.5 rounded-xl border border-border bg-card px-5 py-7 text-center">
                        <StatusGlyph state="done" className="size-6" />
                        <p className="text-sm font-semibold text-foreground">{SUPERVISOR_COPY.nothingNeedsYou}</p>
                        <p className="text-xs text-muted-foreground">{SUPERVISOR_COPY.questionsShowHere}</p>
                      </div>
                    ) : null}
                  </section>

                  {work.length > 0 ? (
                    <section aria-label={SUPERVISOR_COPY.work} className="flex flex-col gap-2">
                      <div className={SECTION_HEADING}>
                        <span>{SUPERVISOR_COPY.work}</span>
                        <span className="tabular-nums">{work.length}</span>
                      </div>
                      {work.map((item) => (
                        <div
                          key={item.goalId}
                          data-testid="work-row"
                          data-origin={item.origin}
                          className="flex items-start gap-2.5 rounded-lg border border-border bg-card px-3 py-2.5"
                        >
                          <StatusGlyph state={WORK_GLYPH[item.runState] ?? "idle"} className="mt-0.5" />
                          <div className="min-w-0 flex-1">
                            <span className={cn("block truncate font-medium text-foreground", PRIMARY)}>{item.title}</span>
                            <span className={cn("block truncate text-muted-foreground", SECONDARY)}>
                              {WORK_ORIGIN_LABEL[item.origin] ?? item.origin} ·{" "}
                              {WORK_STATE_LABEL[item.runState] ?? item.runState.replace(/_/g, " ")}
                            </span>
                            {item.detail ? (
                              <span className={cn("block truncate text-muted-foreground", SECONDARY)}>{item.detail}</span>
                            ) : null}
                            {item.doneMeans.length > 0 ? (
                              <ul
                                aria-label={`Done means for ${item.title}`}
                                className={cn("mt-1.5 flex list-disc flex-col gap-0.5 pl-4 leading-snug text-muted-foreground", SECONDARY)}
                              >
                                {item.doneMeans.map((text, index) => (
                                  <li key={index}>{text}</li>
                                ))}
                              </ul>
                            ) : null}
                          </div>
                        </div>
                      ))}
                    </section>
                  ) : null}

                  {view.handling.length > 0 ? (
                    <section aria-label={SUPERVISOR_COPY.inProgress} className="flex flex-col gap-2">
                      <div className={SECTION_HEADING}>
                        <span>{SUPERVISOR_COPY.inProgress}</span>
                        <span className="tabular-nums">{view.handling.length}</span>
                      </div>
                      {view.handling.map((entry) => {
                        const ref = entry.sessionRef;
                        const session = ref ? snapshot.sessions.find((s) => s.sessionRef === ref) : undefined;
                        const title = session?.title ?? entry.summary;
                        return (
                          <div
                            key={entry.id}
                            data-testid="handling-row"
                            className="flex items-center gap-2.5 rounded-lg border border-border bg-card px-3 py-2.5"
                          >
                            <StatusGlyph state="working" />
                            <button
                              type="button"
                              onClick={() => {
                                if (ref) setSelectedRef(ref);
                              }}
                              className="min-w-0 flex-1 text-left"
                            >
                              <span className={cn("block truncate font-medium text-foreground", PRIMARY)}>
                                {title}
                                {session?.hostLabel ? ` · ${session.hostLabel}` : ""}
                              </span>
                              <span className={cn("block truncate text-muted-foreground", SECONDARY)}>{entry.summary}</span>
                            </button>
                            {ref ? <StopControl title={title} onStop={() => actions.stop(ref)} feedback={feedback} /> : null}
                          </div>
                        );
                      })}
                    </section>
                  ) : null}

                  {prView ? <PrSection view={prView} actions={actions} checks={prChecks} status={prLane?.status} /> : null}
                </fieldset>

                {chat ? (
                  <section aria-label="Chat" data-testid="supervisor-chat-section" className="flex min-h-0 flex-1 flex-col gap-2">
                    <SupervisorChatSurface
                      client={chat.client}
                      variant="desktop"
                      holderUnavailableReason={chat.holderUnavailableReason ?? (readOnly ? CHAT_HOLDER_AWAY : null)}
                      decisionCards={
                        <>
                          {view.decisions
                            // The selected session's question is shown in its details above, not twice.
                            .filter((decision) => decision.sessionRef !== selectedDecision?.sessionRef)
                            .map((decision) => (
                              <LiveDecision
                                key={decision.sessionRef}
                                decision={decision}
                                actions={confirmingActions(decision)}
                                showShortcuts
                                renderSecretRequest={secretRequestFor(decision)}
                              />
                            ))}
                          {confirmed.map((entry) => (
                            <ConfirmedDecision key={entry.promptId} entry={entry} onDone={() => dismissAnswered(entry.promptId)} />
                          ))}
                        </>
                      }
                    />
                  </section>
                ) : null}

                {foldRight ? (
                  <fieldset
                    disabled={readOnly}
                    data-testid="supervisor-folded-side"
                    className={cn(PANEL_FIELDSET, "border-t border-border pt-4")}
                  >
                    {sideSections}
                  </fieldset>
                ) : null}
              </div>
              <fieldset disabled={readOnly} className="m-0 min-w-0 shrink-0 border-0 border-t border-border px-5 py-3">
                <Composer
                  sessions={mentions}
                  voiceConversation={voiceConversation}
                  onSend={async (text, refs) => toComposerResult(await actions.converse(text, refs))}
                />
              </fieldset>
            </div>

            {foldRight ? null : (
              <aside
                data-testid="supervisor-side-column"
                className="flex w-[368px] shrink-0 flex-col overflow-y-auto bg-worktree-sidebar px-4 py-4 scrollbar-sleek"
              >
                <fieldset disabled={readOnly} className={PANEL_FIELDSET}>
                  {sideSections}
                </fieldset>
              </aside>
            )}
          </div>
        )}
      </section>
    </div>
  );
}
