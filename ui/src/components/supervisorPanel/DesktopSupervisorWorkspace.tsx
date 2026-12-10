import { Ellipsis, Pause, Play } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import type { ProjectMemoryActions } from "../../lib/projectMemory";
import type { PanelActionResult, PanelActions } from "../../lib/supervisorPanel/actions";
import { buildAllSessionsList, type SessionFilter } from "../../lib/supervisorPanel/allSessions";
import type { PanelSnapshot, PrLane, WorkOrigin } from "../../lib/supervisorPanel/contract";
import { buildPanelView } from "../../lib/supervisorPanel/model";
import { buildPrLaneView, type WorktreeOnBranch } from "../../lib/supervisorPanel/prLane";
import type { SupervisorRunState, UnifiedSupervisorClient, UnifiedSupervisorView } from "../../lib/unifiedSupervisor";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { ProjectMemorySwitches } from "../supervisor/ProjectMemorySwitches";
import { SupervisorCallButton } from "../supervisor/SupervisorCallButton";
import { BlockerSummary } from "./BlockerSummary";
import { LiveDecision } from "./LiveDecision";
import { localTimeLabel } from "./PanelSurface";
import { PrSection } from "./PrSection";
import { SetupCard } from "./SetupCard";
import { StatusGlyph } from "./StatusGlyph";
import { activeRuleCount, SupervisorRulesList } from "./SupervisorRulesList";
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
  readonly trafficLightClearancePx?: number;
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
  trafficLightClearancePx = 0,
}: DesktopSupervisorWorkspaceProps) {
  const [filter, setFilter] = useState<SessionFilter>("all");
  const [menuOpen, setMenuOpen] = useState(false);
  const [pausing, setPausing] = useState(false);
  const [setupPending, setSetupPending] = useState(false);
  const [setupError, setSetupError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  const view = useMemo(() => (snapshot ? buildPanelView(snapshot, { nowMs }) : null), [snapshot, nowMs]);
  const allSessions = useMemo(
    () => (snapshot && view ? buildAllSessionsList(snapshot, view, nowMs) : []),
    [snapshot, view, nowMs],
  );
  const prView = useMemo(
    () => (prLane ? buildPrLaneView(prLane, worktrees ?? []) : null),
    [prLane, worktrees],
  );

  useEffect(() => {
    if (!menuOpen) return;
    const onClose = (event: Event) => {
      if (event instanceof KeyboardEvent ? event.key === "Escape" : !menuRef.current?.contains(event.target as Node)) {
        setMenuOpen(false);
      }
    };
    document.addEventListener("pointerdown", onClose);
    document.addEventListener("keydown", onClose);
    return () => {
      document.removeEventListener("pointerdown", onClose);
      document.removeEventListener("keydown", onClose);
    };
  }, [menuOpen]);

  useEffect(() => {
    const first = view?.decisions[0];
    if (!first || menuOpen) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing) return;
      const target = event.target instanceof HTMLElement ? event.target : null;
      if (
        target &&
        (target.tagName === "INPUT" ||
          target.tagName === "TEXTAREA" ||
          target.tagName === "SELECT" ||
          target.tagName === "BUTTON" ||
          target.isContentEditable ||
          target.closest("[role='dialog']"))
      ) {
        return;
      }
      const recommended = first.options.find((opt) => opt.recommended);
      if (!recommended) return;
      if (event.key === "Enter" && !event.metaKey && !event.ctrlKey && !event.altKey && !event.shiftKey) {
        event.preventDefault();
        void report(
          actions.answer(
            { sessionRef: first.sessionRef, promptId: first.promptId, screenRevision: first.screenRevision },
            recommended.index,
          ),
        );
      } else if (event.key === "Backspace" && (event.metaKey || event.ctrlKey)) {
        const alternate = first.options.find((opt) => !opt.recommended);
        if (!alternate) return;
        event.preventDefault();
        void report(
          actions.answer(
            { sessionRef: first.sessionRef, promptId: first.promptId, screenRevision: first.screenRevision },
            alternate.index,
          ),
        );
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [actions, menuOpen, view]);

  const report = async (resultPromise: Promise<PanelActionResult>) => {
    const result = await resultPromise;
    setActionError(result.ok ? null : result.message);
  };

  const togglePause = async () => {
    if (!view || pausing) return;
    setPausing(true);
    setMenuOpen(false);
    await report(actions.setPaused(!view.paused));
    setPausing(false);
  };

  const turnOn = async () => {
    if (setupPending) return;
    setSetupPending(true);
    setSetupError(null);
    const result = await actions.turnOn();
    setSetupPending(false);
    if (!result.ok) setSetupError(result.message);
  };

  const waitingSessions = allSessions.filter((s) => s.bucket === "waiting");
  const runningSessions = allSessions.filter((s) => s.bucket === "running");
  const finishedSessions = allSessions.filter((s) => s.bucket === "finished");
  const rulesOnCount = snapshot ? activeRuleCount(snapshot.rules) : 0;
  // An older hub sends no work list: the section stays out.
  const work = snapshot?.work ?? [];

  const summaryLine = (() => {
    if (!view) return "Loading supervisor…";
    if (view.paused) return `Paused · watching ${allSessions.length} sessions`;
    const needsTotal = view.decisions.length + view.waitingCount;
    if (needsTotal > 0) {
      const noun = needsTotal === 1 ? "question" : "questions";
      return `${needsTotal} ${noun} for you · watching ${allSessions.length} sessions`;
    }
    return `Watching ${allSessions.length} ${allSessions.length === 1 ? "session" : "sessions"}`;
  })();

  const callConverse = (text: string) =>
    actions.converse(text, []).then((result) => (result.ok && result.reply ? result.reply.text : ""));

  const renderSidebarRow = (item: (typeof allSessions)[number]) => (
    <button
      key={item.sessionRef}
      type="button"
      data-testid="session-row"
      data-state={item.glyph}
      onClick={() => actions.openSession(item.sessionRef)}
      className="flex min-h-9 w-full items-center gap-2 rounded-[7px] px-2.5 py-1 text-left transition-colors hover:bg-white/[0.06] focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      <StatusGlyph state={item.glyph} />
      <span className="min-w-0 flex-1">
        <span className="block truncate text-[12.5px] font-medium text-foreground">{item.title}</span>
        <span className="block truncate text-[11px] text-muted-foreground">{item.detail}</span>
      </span>
      {item.age ? (
        <span
          className={cn(
            "shrink-0 text-[11px] tabular-nums",
            item.bucket === "waiting"
              ? "text-status-warning"
              : item.retrying
                ? "text-status-working"
                : "text-muted-foreground",
          )}
        >
          {item.age}
        </span>
      ) : null}
    </button>
  );

  return (
    <div
      data-testid="desktop-supervisor-workspace"
      className="flex h-full min-h-0 min-w-0 flex-1 overflow-hidden bg-background text-foreground"
    >
      <aside className="flex w-[256px] shrink-0 flex-col border-r border-border bg-worktree-sidebar">
        <div
          data-tauri-drag-region="true"
          className="flex h-11 shrink-0 items-center justify-between pr-2.5"
          style={{ paddingLeft: `${trafficLightClearancePx + 16}px` }}
        >
          <span className="text-[13.5px] font-semibold text-foreground">All sessions</span>
          {snapshot && !snapshot.setupRequired && view ? (
            <div ref={menuRef} className="relative">
              <button
                type="button"
                aria-label="More supervisor actions"
                aria-haspopup="menu"
                aria-expanded={menuOpen}
                onClick={() => setMenuOpen((open) => !open)}
                className="grid size-7 place-items-center rounded-[7px] text-muted-foreground transition-colors hover:bg-white/[0.08] hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <Ellipsis aria-hidden className="size-4" />
              </button>
              {menuOpen ? (
                <div
                  role="menu"
                  className="absolute right-0 top-full z-30 mt-1 min-w-[180px] rounded-[10px] border border-border bg-popover p-1 shadow-elevation-4"
                >
                  <button
                    type="button"
                    role="menuitem"
                    disabled={pausing}
                    onClick={() => void togglePause()}
                    className="flex h-8 w-full items-center justify-between rounded-md px-2.5 text-left text-[12.5px] text-foreground hover:bg-surface-hover disabled:opacity-50"
                  >
                    <span>{view.paused ? "Resume supervisor" : "Pause supervisor"}</span>
                    {view.paused ? <Play aria-hidden className="size-3.5" /> : <Pause aria-hidden className="size-3.5" />}
                  </button>
                </div>
              ) : null}
            </div>
          ) : null}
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
                "inline-flex h-6 items-center rounded-md px-2 text-[11.5px] transition-colors",
                filter === key
                  ? "bg-accent font-medium text-foreground"
                  : "bg-card/60 text-muted-foreground hover:text-foreground",
              )}
            >
              {label}
            </button>
          ))}
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto px-2 pb-3 scrollbar-sleek">
          {(filter === "all" || filter === "waiting") && waitingSessions.length > 0 ? (
            <section aria-label="Waiting for you" className="mb-2">
              <div className="flex items-center justify-between px-2 py-1 text-[11px] font-medium text-muted-foreground">
                <span>Waiting for you</span>
                <span className="tabular-nums">{waitingSessions.length}</span>
              </div>
              <div className="flex flex-col gap-0.5">{waitingSessions.map(renderSidebarRow)}</div>
            </section>
          ) : null}

          {(filter === "all" || filter === "running") && runningSessions.length > 0 ? (
            <section aria-label="Running" className="mb-2">
              <div className="flex items-center justify-between px-2 py-1 text-[11px] font-medium text-muted-foreground">
                <span>Running</span>
                <span className="tabular-nums">{runningSessions.length}</span>
              </div>
              <div className="flex flex-col gap-0.5">{runningSessions.map(renderSidebarRow)}</div>
            </section>
          ) : null}

          {filter === "all" && finishedSessions.length > 0 ? (
            <section aria-label="Finished">
              <div className="flex items-center justify-between px-2 py-1 text-[11px] font-medium text-muted-foreground">
                <span>Finished</span>
                <span className="tabular-nums">{finishedSessions.length}</span>
              </div>
              <div className="flex flex-col gap-0.5">{finishedSessions.map(renderSidebarRow)}</div>
            </section>
          ) : null}

          {allSessions.length === 0 && snapshot && !snapshot.setupRequired ? (
            <p className="px-2.5 py-4 text-xs text-muted-foreground">No active sessions yet.</p>
          ) : null}
        </div>
      </aside>

      <section className="flex min-h-0 min-w-0 flex-1 flex-col">
        <header
          data-tauri-drag-region="true"
          data-testid="supervisor-status-line"
          className="flex h-11 shrink-0 items-center gap-2.5 border-b border-border px-5"
        >
          <h1 className="text-sm font-semibold text-foreground">Supervisor</h1>
          <span className="truncate text-xs text-muted-foreground">{summaryLine}</span>
          {snapshot && !snapshot.setupRequired ? (
            <div className="ml-auto flex items-center gap-2">
              <SupervisorCallButton
                variant="pill"
                view={call?.view ?? null}
                client={call?.client ?? null}
                projectId={call?.projectId ?? null}
                port={call?.port !== undefined ? call.port : call?.client ? undefined : null}
                onConverse={callConverse}
              />
            </div>
          ) : null}
        </header>

        {standby ? (
          <div className="flex-1 overflow-y-auto p-6 scrollbar-sleek">
            <div className="max-w-lg">{standby}</div>
          </div>
        ) : !snapshot || !view ? (
          <div className="flex flex-1 items-center justify-center text-xs text-muted-foreground">
            Loading supervisor…
          </div>
        ) : view.setupRequired ? (
          <div className="flex-1 overflow-y-auto p-6 scrollbar-sleek">
            <div className="max-w-md">
              <SetupCard
                computer={computerLabel ?? "this computer"}
                onTurnOn={() => void turnOn()}
                pending={setupPending}
                error={setupError}
              />
            </div>
          </div>
        ) : (
          <div className="flex min-h-0 flex-1">
            <div className="flex min-h-0 min-w-0 flex-1 flex-col gap-4 overflow-y-auto border-r border-border px-5 py-4 scrollbar-sleek">
              {lease}
              {actionError ? (
                <p role="alert" data-testid="supervisor-panel-error" className="text-xs text-status-warning">
                  {actionError}
                </p>
              ) : null}
              {view.paused ? (
                <div className="flex items-center gap-3 rounded-xl border border-border bg-card px-3.5 py-2.5">
                  <Pause aria-hidden className="size-4 shrink-0 text-muted-foreground" />
                  <div className="min-w-0 flex-1">
                    <p className="text-[13px] font-semibold text-foreground">Supervisor is paused</p>
                    <p className="text-xs text-muted-foreground">Nothing is answered or retried until you resume.</p>
                  </div>
                  <button
                    type="button"
                    disabled={pausing}
                    onClick={() => void togglePause()}
                    className="inline-flex h-7 items-center rounded-md bg-primary/15 px-3 text-xs font-semibold text-status-working disabled:opacity-50"
                  >
                    Resume
                  </button>
                </div>
              ) : null}

              <BlockerSummary blockers={view.blockers} onOpen={actions.openSession} />

              <section aria-label="Needs you" className="flex flex-col gap-3">
                <div className="flex items-center justify-between px-0.5 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                  <span>Needs you</span>
                  <span className="tabular-nums">{view.decisions.length + view.waitingCount}</span>
                </div>
                {view.decisions.length > 0 ? (
                  view.decisions.map((decision, idx) => (
                    <LiveDecision
                      key={decision.sessionRef}
                      decision={decision}
                      actions={actions}
                      showShortcuts={idx === 0}
                    />
                  ))
                ) : view.waitingCount > 0 ? (
                  <div className="flex flex-col gap-1">
                    {waitingSessions.map(renderSidebarRow)}
                  </div>
                ) : (
                  <div className="flex flex-col items-center gap-1.5 rounded-xl border border-border bg-card px-5 py-7 text-center">
                    <StatusGlyph state="done" className="size-6" />
                    <p className="text-sm font-semibold text-foreground">Nothing needs you</p>
                    <p className="text-xs text-muted-foreground">Questions will show up here.</p>
                  </div>
                )}
              </section>

              {work.length > 0 ? (
                <section aria-label="Work" className="flex flex-col gap-2">
                  <div className="flex items-center justify-between px-0.5 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                    <span>Work</span>
                    <span className="tabular-nums">{work.length}</span>
                  </div>
                  {work.map((item) => (
                    <div
                      key={item.goalId}
                      data-testid="work-row"
                      data-origin={item.origin}
                      className="flex items-start gap-2.5 rounded-[10px] border border-border bg-card px-3 py-2.5"
                    >
                      <StatusGlyph state={WORK_GLYPH[item.runState] ?? "idle"} className="mt-0.5" />
                      <div className="min-w-0 flex-1">
                        <span className="block truncate text-[13px] font-medium text-foreground">{item.title}</span>
                        <span className="block truncate text-xs text-muted-foreground">
                          {WORK_ORIGIN_LABEL[item.origin] ?? item.origin} ·{" "}
                          {WORK_STATE_LABEL[item.runState] ?? item.runState.replace(/_/g, " ")}
                        </span>
                        {item.detail ? (
                          <span className="block truncate text-[11.5px] text-muted-foreground">{item.detail}</span>
                        ) : null}
                        {item.doneMeans.length > 0 ? (
                          <ul
                            aria-label={`Done means for ${item.title}`}
                            className="mt-1.5 flex list-disc flex-col gap-0.5 pl-4 text-[11.5px] leading-snug text-muted-foreground"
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
                <section aria-label="In progress" className="flex flex-col gap-2">
                  <div className="flex items-center justify-between px-0.5 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                    <span>In progress</span>
                    <span className="tabular-nums">{view.handling.length}</span>
                  </div>
                  {view.handling.map((entry) => {
                    const ref = entry.sessionRef;
                    const session = ref ? snapshot.sessions.find((s) => s.sessionRef === ref) : undefined;
                    return (
                      <div
                        key={entry.id}
                        data-testid="handling-row"
                        className="flex items-center gap-2.5 rounded-[10px] border border-border bg-card px-3 py-2.5"
                      >
                        <StatusGlyph state="working" />
                        <button
                          type="button"
                          onClick={() => {
                            if (ref) actions.openSession(ref);
                          }}
                          className="min-w-0 flex-1 text-left"
                        >
                          <span className="block truncate text-[13px] font-medium text-foreground">
                            {session?.title ?? entry.summary}
                            {session?.hostLabel ? ` · ${session.hostLabel}` : ""}
                          </span>
                          <span className="block truncate text-xs text-muted-foreground">{entry.summary}</span>
                        </button>
                        {ref ? (
                          <button
                            type="button"
                            aria-label={`Stop ${session?.title ?? entry.summary}`}
                            onClick={() => void report(actions.stop(ref))}
                            className="inline-flex h-7 shrink-0 items-center rounded-md bg-secondary px-3 text-xs font-semibold text-foreground hover:bg-accent"
                          >
                            Stop
                          </button>
                        ) : null}
                      </div>
                    );
                  })}
                </section>
              ) : null}

              {prView ? <PrSection view={prView} actions={actions} /> : null}
            </div>

            <aside className="flex w-[368px] shrink-0 flex-col gap-4 overflow-y-auto bg-worktree-sidebar px-4 py-4 scrollbar-sleek">
              <section aria-label="Done automatically" className="flex flex-col gap-2">
                <div className="flex items-center justify-between px-0.5 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                  <span>Done automatically · today</span>
                  <span className="tabular-nums">{view.log.total}</span>
                </div>
                {view.log.all.length === 0 ? (
                  <p className="rounded-[9px] bg-card px-3 py-3 text-xs text-muted-foreground">
                    Nothing handled automatically today.
                  </p>
                ) : (
                  <ul className="flex flex-col gap-2">
                    {view.log.all.slice(0, 6).map((entry) => (
                      <li
                        key={entry.id}
                        data-testid="action-log-line"
                        className="flex flex-col gap-1 rounded-[9px] bg-card px-3 py-2"
                      >
                        <div className="flex items-center gap-1.5 text-[12.5px] text-foreground">
                          <StatusGlyph state="done" className="size-3.5" />
                          <span className="min-w-0 flex-1 truncate">
                            {entry.summary}
                            {entry.unverified ? (
                              <span className="ml-1.5 rounded bg-muted px-1 py-0.5 text-[10px] text-muted-foreground">
                                Unverified
                              </span>
                            ) : null}
                          </span>
                          <span className="shrink-0 text-[11px] tabular-nums text-muted-foreground">
                            {localTimeLabel(entry.createdAtMs)}
                          </span>
                        </div>
                        <p className="text-[11.5px] leading-snug text-muted-foreground">{entry.basis}</p>
                        {entry.undoable ? (
                          <div className="pt-0.5">
                            <button
                              type="button"
                              aria-label={`Undo: ${entry.summary}`}
                              onClick={() => void report(actions.undo(entry.id))}
                              className="inline-flex h-[22px] items-center rounded-[5px] bg-primary/15 px-2 text-[11.5px] font-semibold text-status-working hover:bg-primary/25"
                            >
                              Undo
                            </button>
                          </div>
                        ) : null}
                      </li>
                    ))}
                  </ul>
                )}
              </section>

              <section aria-label="Rules" className="flex flex-col gap-2">
                <div className="flex items-center justify-between px-0.5 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                  <span>Rules</span>
                  <span className="tabular-nums">{rulesOnCount} on</span>
                </div>
                <SupervisorRulesList
                  rules={snapshot.rules}
                  onChangeRule={(instruction) => actions.converse(instruction, [])}
                />
              </section>

              {projectMemory ? <ProjectMemorySwitches actions={projectMemory} /> : null}
            </aside>
          </div>
        )}
      </section>
    </div>
  );
}
