import {
  ChevronLeft,
  ChevronRight,
  Ellipsis,
  History,
  Layers,
  Palette,
  Pause,
  Play,
  Plus,
  Shield,
  UserRound,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { SupervisorCallButton } from "../../components/supervisor/SupervisorCallButton";
import { LiveDecision } from "../../components/supervisorPanel/LiveDecision";
import { localTimeLabel } from "../../components/supervisorPanel/PanelSurface";
import { PrSection } from "../../components/supervisorPanel/PrSection";
import { SetupCard } from "../../components/supervisorPanel/SetupCard";
import { StatusGlyph } from "../../components/supervisorPanel/StatusGlyph";
import { activeRuleCount, SupervisorRulesList } from "../../components/supervisorPanel/SupervisorRulesList";
import { cn } from "../../lib/cn";
import type { PanelActionResult, PanelActions } from "../../lib/supervisorPanel/actions";
import { buildAllSessionsList, type SessionFilter } from "../../lib/supervisorPanel/allSessions";
import type { PrLane } from "../../lib/supervisorPanel/contract";
import { buildPanelView } from "../../lib/supervisorPanel/model";
import { buildPrLaneView } from "../../lib/supervisorPanel/prLane";
import type { TranscriptSource } from "../../lib/supervisorPanel/useTranscript";
import type { UnifiedSupervisorClient, UnifiedSupervisorView } from "../../lib/unifiedSupervisor";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { PullToRefreshIndicator } from "../home/PullToRefreshIndicator";
import { pullContentProps, usePullToRefresh } from "../home/usePullToRefresh";
import type { PanelState } from "./usePhonePanel";

export type PhoneSupervisorHomeProps = {
  readonly state: PanelState;
  readonly now: number;
  readonly actions: PanelActions;
  readonly transcript?: TranscriptSource;
  readonly onRefresh: () => Promise<unknown> | void;
  readonly onStartSession?: () => void;
  readonly computerLabel?: string;
  readonly headerAction?: ReactNode;
  readonly onOpenAccount?: () => void;
  readonly onOpenAppearance?: () => void;
  readonly resume?: { readonly title: string; readonly subtitle: string; readonly onOpen: () => void } | null;
  readonly lease?: ReactNode;
  readonly suppressSetupCard?: boolean;
  readonly prLane?: PrLane | null;
  readonly voice?: {
    readonly port: VoiceCallPort;
    readonly view: UnifiedSupervisorView;
    readonly client: UnifiedSupervisorClient;
    readonly projectId: string | null;
  } | null;
};

type PhoneSupervisorSubview = "home" | "sessions" | "activity" | "rules";

const ROW_BUTTON =
  "flex min-h-[54px] w-full min-w-0 items-center gap-3 px-4 py-2.5 text-left transition-colors hover:bg-chat-row-hover active:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
const INSET_DIVIDER = "relative before:pointer-events-none before:absolute before:left-[52px] before:right-0 before:top-0 before:h-px before:bg-chat-border/50";
const PLAIN_DIVIDER = "relative before:pointer-events-none before:absolute before:left-4 before:right-0 before:top-0 before:h-px before:bg-chat-border/50";

export function PhoneSupervisorHome(props: PhoneSupervisorHomeProps) {
  const { state, now, actions, headerAction, onOpenAccount, onOpenAppearance, resume, onStartSession } = props;
  const scrollRef = useRef<HTMLDivElement>(null);
  const pull = usePullToRefresh(scrollRef, props.onRefresh);
  const pullContent = pullContentProps(pull);

  const [subview, setSubview] = useState<PhoneSupervisorSubview>("home");
  const [decisionIdx, setDecisionIdx] = useState(0);
  const [sessionFilter, setSessionFilter] = useState<SessionFilter>("all");
  const [menuOpen, setMenuOpen] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const [pausing, setPausing] = useState(false);
  const [setupPending, setSetupPending] = useState(false);
  const [setupError, setSetupError] = useState<string | null>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  const snapshot = state.kind === "ready" ? state.snapshot : null;
  const view = useMemo(() => (snapshot ? buildPanelView(snapshot, { nowMs: now }) : null), [snapshot, now]);
  const allSessions = useMemo(
    () => (snapshot && view ? buildAllSessionsList(snapshot, view, now) : []),
    [snapshot, view, now],
  );
  const prView = useMemo(
    () => (props.prLane ? buildPrLaneView(props.prLane, []) : null),
    [props.prLane],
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

  const decisionCount = view?.decisions.length ?? 0;
  const clampedDecisionIdx = decisionCount > 0 ? Math.min(decisionIdx, decisionCount - 1) : 0;
  const activeDecision = view && decisionCount > 0 ? view.decisions[clampedDecisionIdx] : null;

  const report = async (call: Promise<PanelActionResult>) => {
    const result = await call;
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

  const subtitle = (() => {
    if (!view || view.setupRequired || props.suppressSetupCard) return "";
    if (view.paused) return `Paused · watching ${allSessions.length} sessions`;
    const needsTotal = view.decisions.length + view.waitingCount;
    if (needsTotal > 0) {
      const noun = needsTotal === 1 ? "question" : "questions";
      return `${needsTotal} ${noun} for you · watching ${allSessions.length}`;
    }
    return `Watching ${allSessions.length} ${allSessions.length === 1 ? "session" : "sessions"}`;
  })();

  const callConverse = (text: string) =>
    actions.converse(text, []).then((result) => (result.ok && result.reply ? result.reply.text : ""));

  const renderSessionRow = (item: (typeof allSessions)[number], idx: number) => (
    <button
      key={item.sessionRef}
      type="button"
      data-testid="session-row"
      data-state={item.glyph}
      onClick={() => actions.openSession(item.sessionRef)}
      className={cn(ROW_BUTTON, idx > 0 && INSET_DIVIDER)}
    >
      <span className="grid size-6 shrink-0 place-items-center">
        <StatusGlyph state={item.glyph} />
      </span>
      <span className="min-w-0 flex-1">
        <span className="block truncate text-[16px] leading-[21px] text-chat-foreground">{item.title}</span>
        <span className="block truncate text-[13.5px] leading-[18px] text-chat-foreground-secondary">{item.detail}</span>
      </span>
      {item.statusLabel ? (
        <span
          className={cn(
            "shrink-0 text-[13.5px] font-medium",
            item.retrying ? "text-status-working" : "text-status-warning",
          )}
        >
          {item.statusLabel}
        </span>
      ) : null}
      <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
    </button>
  );

  return (
    <div
      data-testid="phone-supervisor-home"
      data-subview={subview}
      className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen"
    >
      <main className="flex min-h-0 min-w-0 flex-1 flex-col">
        <div ref={scrollRef} className="relative flex min-h-0 flex-1 flex-col overflow-y-auto overscroll-y-contain scrollbar-sleek">
          <PullToRefreshIndicator {...pull} />
          <div className={cn("flex w-full flex-col gap-4 px-4 pb-6 pt-1", pullContent.className)} style={pullContent.style}>
            {subview === "home" ? (
              <>
                <header className="flex flex-col gap-0.5" data-testid="supervisor-status-line">
                  <div className="flex min-h-11 items-center justify-between gap-2">
                    <h1 className="min-w-0 truncate pl-1 text-[20px] font-bold leading-7 tracking-[-0.015em] text-chat-foreground">
                      Supervisor
                    </h1>
                    <div className="-mr-1 flex shrink-0 items-center gap-0.5">
                      {snapshot && !snapshot.setupRequired ? (
                        <SupervisorCallButton
                          variant="mobile"
                          view={props.voice?.view ?? null}
                          client={props.voice?.client ?? null}
                          projectId={props.voice?.projectId ?? null}
                          port={props.voice ? () => props.voice!.port : null}
                          onConverse={callConverse}
                        />
                      ) : null}
                      {(snapshot && !snapshot.setupRequired) || onStartSession || onOpenAppearance || onOpenAccount ? (
                        <div ref={menuRef} className="relative">
                          <button
                            type="button"
                            aria-label="More supervisor actions"
                            aria-haspopup="menu"
                            aria-expanded={menuOpen}
                            data-testid="phone-supervisor-more"
                            onClick={() => setMenuOpen((open) => !open)}
                            className="grid size-11 place-items-center rounded-full text-chat-link transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                          >
                            <span className="grid size-[34px] place-items-center rounded-full bg-chat-surface-raised">
                              <Ellipsis aria-hidden className="size-4" />
                            </span>
                          </button>
                          {menuOpen ? (
                            <div
                              role="menu"
                              className="absolute right-0 top-full z-30 mt-1 min-w-[210px] overflow-hidden rounded-[13px] border border-chat-border bg-popover p-1 shadow-elevation-4"
                            >
                              {snapshot && !snapshot.setupRequired && view ? (
                                <button
                                  type="button"
                                  role="menuitem"
                                  disabled={pausing}
                                  onClick={() => void togglePause()}
                                  className="flex min-h-11 w-full items-center justify-between rounded-lg px-3 text-left text-sm text-foreground hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
                                >
                                  <span>{view.paused ? "Resume supervisor" : "Pause supervisor"}</span>
                                  {view.paused ? <Play aria-hidden className="size-4" /> : <Pause aria-hidden className="size-4" />}
                                </button>
                              ) : null}
                              {onStartSession ? (
                                <button
                                  type="button"
                                  role="menuitem"
                                  onClick={() => {
                                    setMenuOpen(false);
                                    onStartSession();
                                  }}
                                  className="flex min-h-11 w-full items-center justify-between rounded-lg px-3 text-left text-sm text-foreground hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                >
                                  <span>New session</span>
                                  <Plus aria-hidden className="size-4" />
                                </button>
                              ) : null}
                              {onOpenAppearance ? (
                                <button
                                  type="button"
                                  role="menuitem"
                                  onClick={() => {
                                    setMenuOpen(false);
                                    onOpenAppearance();
                                  }}
                                  className="flex min-h-11 w-full items-center justify-between rounded-lg px-3 text-left text-sm text-foreground hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                >
                                  <span>Appearance</span>
                                  <Palette aria-hidden className="size-4" />
                                </button>
                              ) : null}
                              {onOpenAccount ? (
                                <button
                                  type="button"
                                  role="menuitem"
                                  data-testid="account-open"
                                  onClick={() => {
                                    setMenuOpen(false);
                                    onOpenAccount();
                                  }}
                                  className="flex min-h-11 w-full items-center justify-between rounded-lg px-3 text-left text-sm text-foreground hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                >
                                  <span>Account</span>
                                  <UserRound aria-hidden className="size-4" />
                                </button>
                              ) : null}
                            </div>
                          ) : null}
                        </div>
                      ) : null}
                      {headerAction}
                    </div>
                  </div>
                  {subtitle ? (
                    <p className="pl-1 text-[13.5px] leading-snug text-chat-foreground-secondary">{subtitle}</p>
                  ) : null}
                </header>

                {props.lease}

                {actionError ? (
                  <p role="alert" data-testid="supervisor-panel-error" className="px-1 text-sm text-status-warning">
                    {actionError}
                  </p>
                ) : null}

                {state.kind === "loading" ? (
                  <p data-testid="phone-panel-loading" className="px-1 text-sm text-chat-foreground-secondary">
                    Checking your computers…
                  </p>
                ) : snapshot && view ? (
                  view.setupRequired ? (
                    props.suppressSetupCard ? null : (
                      <SetupCard
                        touch
                        computer={props.computerLabel ?? "this computer"}
                        onTurnOn={() => void turnOn()}
                        pending={setupPending}
                        error={setupError}
                      />
                    )
                  ) : (
                    <>
                      {view.paused ? (
                        <div className="flex items-center gap-3 rounded-[14px] bg-chat-surface-raised px-4 py-3">
                          <Pause aria-hidden className="size-5 shrink-0 text-chat-foreground-secondary" />
                          <div className="min-w-0 flex-1">
                            <p className="text-[16px] font-semibold text-chat-foreground">Supervisor is paused</p>
                            <p className="text-sm text-chat-foreground-secondary">
                              Nothing is answered or retried until you resume.
                            </p>
                          </div>
                          <button
                            type="button"
                            disabled={pausing}
                            onClick={() => void togglePause()}
                            className="inline-flex min-h-11 shrink-0 items-center justify-center rounded-[10px] bg-primary/15 px-3.5 text-sm font-semibold text-chat-link disabled:opacity-50"
                          >
                            Resume
                          </button>
                        </div>
                      ) : null}

                      {activeDecision ? (
                        <section aria-label="Needs you" className="flex flex-col gap-2">
                          <LiveDecision
                            key={activeDecision.sessionRef}
                            decision={activeDecision}
                            actions={actions}
                            touch
                          />
                          {decisionCount > 1 ? (
                            <div className="-my-1.5 flex items-center justify-center gap-2" data-testid="decision-pager">
                              <button
                                type="button"
                                aria-label="Previous question"
                                disabled={clampedDecisionIdx === 0}
                                onClick={() => setDecisionIdx((i) => Math.max(0, i - 1))}
                                className="grid size-11 place-items-center rounded-full text-chat-foreground-secondary transition-colors hover:text-chat-foreground disabled:opacity-30"
                              >
                                <ChevronLeft aria-hidden className="size-4" />
                              </button>
                              <div className="flex items-center gap-[7px]" aria-label={`Question ${clampedDecisionIdx + 1} of ${decisionCount}`}>
                                {view.decisions.map((item, idx) => (
                                  <span
                                    key={item.sessionRef}
                                    className={cn(
                                      "size-[7px] rounded-full transition-colors",
                                      idx === clampedDecisionIdx ? "bg-chat-foreground" : "bg-chat-foreground-tertiary/50",
                                    )}
                                  />
                                ))}
                              </div>
                              <button
                                type="button"
                                aria-label="Next question"
                                disabled={clampedDecisionIdx >= decisionCount - 1}
                                onClick={() => setDecisionIdx((i) => Math.min(decisionCount - 1, i + 1))}
                                className="grid size-11 place-items-center rounded-full text-chat-foreground-secondary transition-colors hover:text-chat-foreground disabled:opacity-30"
                              >
                                <ChevronRight aria-hidden className="size-4" />
                              </button>
                            </div>
                          ) : null}
                        </section>
                      ) : view.waitingCount > 0 ? (
                        <section aria-label="Needs you" className="overflow-hidden rounded-[14px] bg-chat-surface-raised">
                          {waitingSessions.map(renderSessionRow)}
                        </section>
                      ) : (
                        <div className="flex flex-col items-center gap-1.5 rounded-[20px] bg-chat-surface-raised px-5 py-7 text-center">
                          <StatusGlyph state="done" className="size-6" />
                          <p className="text-[17px] font-semibold text-chat-foreground">Nothing needs you</p>
                          <p className="text-sm text-chat-foreground-secondary">Questions will show up here.</p>
                        </div>
                      )}

                      <nav
                        aria-label="Supervisor sections"
                        className="overflow-hidden rounded-[14px] bg-chat-surface-raised"
                      >
                        <button
                          type="button"
                          data-testid="phone-supervisor-open-sessions"
                          onClick={() => setSubview("sessions")}
                          className={ROW_BUTTON}
                        >
                          <span className="grid size-6 shrink-0 place-items-center text-chat-foreground-secondary">
                            <Layers aria-hidden className="size-4" />
                          </span>
                          <span className="min-w-0 flex-1 text-[16.5px] leading-[21px] text-chat-foreground">All sessions</span>
                          <span className="text-[16.5px] tabular-nums text-chat-foreground-secondary">
                            {allSessions.length}
                          </span>
                          <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
                        </button>
                        <button
                          type="button"
                          data-testid="phone-supervisor-open-activity"
                          onClick={() => setSubview("activity")}
                          className={cn(ROW_BUTTON, INSET_DIVIDER)}
                        >
                          <span className="grid size-6 shrink-0 place-items-center text-chat-foreground-secondary">
                            <History aria-hidden className="size-4" />
                          </span>
                          <span className="min-w-0 flex-1 text-[16.5px] leading-[21px] text-chat-foreground">Done automatically</span>
                          <span className="text-[16.5px] tabular-nums text-chat-foreground-secondary">
                            {view.log.total + view.handling.length}
                          </span>
                          <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
                        </button>
                        <button
                          type="button"
                          data-testid="phone-supervisor-open-rules"
                          onClick={() => setSubview("rules")}
                          className={cn(ROW_BUTTON, INSET_DIVIDER)}
                        >
                          <span className="grid size-6 shrink-0 place-items-center text-chat-foreground-secondary">
                            <Shield aria-hidden className="size-4" />
                          </span>
                          <span className="min-w-0 flex-1 text-[16.5px] leading-[21px] text-chat-foreground">Rules</span>
                          <span className="text-[16.5px] tabular-nums text-chat-foreground-secondary">
                            {rulesOnCount} on
                          </span>
                          <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
                        </button>
                      </nav>

                      {prView ? <PrSection view={prView} actions={actions} touch /> : null}
                    </>
                  )
                ) : (
                  <p
                    data-testid="phone-panel-error"
                    role="alert"
                    className="rounded-xl bg-chat-surface px-4 py-3 text-sm text-chat-foreground-secondary"
                  >
                    {state.kind === "error"
                      ? state.message
                      : "The supervisor is not available on this computer yet."}{" "}
                    Pull down to try again.
                  </p>
                )}
              </>
            ) : subview === "sessions" ? (
              <div data-testid="phone-supervisor-subview" className="flex flex-col gap-3.5">
                <header className="flex min-h-11 items-center justify-between gap-2">
                  <div className="-ml-2 flex min-w-0 flex-1 items-center gap-0.5">
                    <button
                      type="button"
                      aria-label="Back to Supervisor"
                      onClick={() => setSubview("home")}
                      className="grid size-11 shrink-0 place-items-center rounded-full text-chat-link transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      <ChevronLeft aria-hidden className="size-6" />
                    </button>
                    <h1 className="min-w-0 truncate text-[20px] font-bold leading-7 tracking-[-0.015em] text-chat-foreground">
                      All sessions
                    </h1>
                  </div>
                  {onStartSession ? (
                    <button
                      type="button"
                      aria-label="Start a session"
                      onClick={onStartSession}
                      className="-mr-1 grid size-11 shrink-0 place-items-center rounded-full text-chat-link transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      <span className="grid size-[34px] place-items-center rounded-full bg-chat-surface-raised">
                        <Plus aria-hidden className="size-[18px]" />
                      </span>
                    </button>
                  ) : null}
                </header>
                <div
                  role="tablist"
                  aria-label="Filter sessions"
                  className="grid grid-cols-3 rounded-[9px] bg-chat-surface p-0.5"
                >
                  {(
                    [
                      ["all", `All · ${allSessions.length}`],
                      ["waiting", `Waiting · ${waitingSessions.length}`],
                      ["running", `Running · ${runningSessions.length}`],
                    ] as const
                  ).map(([key, label]) => (
                    <button
                      key={key}
                      type="button"
                      role="tab"
                      aria-selected={sessionFilter === key}
                      onClick={() => setSessionFilter(key)}
                      className={cn(
                        "h-8 rounded-[7px] text-[13px] font-semibold transition-colors",
                        sessionFilter === key
                          ? "bg-chat-surface-raised text-chat-foreground shadow-sm"
                          : "text-chat-foreground-secondary",
                      )}
                    >
                      {label}
                    </button>
                  ))}
                </div>

                {(sessionFilter === "all" || sessionFilter === "waiting") && waitingSessions.length > 0 ? (
                  <section aria-label="Waiting for you" className="flex flex-col gap-1.5">
                    <h2 className="flex items-center justify-between px-3.5 text-[12.5px] uppercase tracking-[0.02em] text-chat-foreground-secondary">
                      <span>Waiting for you</span>
                      <span className="tabular-nums">{waitingSessions.length}</span>
                    </h2>
                    <div className="overflow-hidden rounded-[14px] bg-chat-surface-raised">
                      {waitingSessions.map(renderSessionRow)}
                    </div>
                  </section>
                ) : null}

                {(sessionFilter === "all" || sessionFilter === "running") && runningSessions.length > 0 ? (
                  <section aria-label="Running" className="flex flex-col gap-1.5">
                    <h2 className="flex items-center justify-between px-3.5 text-[12.5px] uppercase tracking-[0.02em] text-chat-foreground-secondary">
                      <span>Running</span>
                      <span className="tabular-nums">{runningSessions.length}</span>
                    </h2>
                    <div className="overflow-hidden rounded-[14px] bg-chat-surface-raised">
                      {runningSessions.map(renderSessionRow)}
                    </div>
                  </section>
                ) : null}

                {sessionFilter === "all" && finishedSessions.length > 0 ? (
                  <section aria-label="Finished" className="flex flex-col gap-1.5">
                    <h2 className="flex items-center justify-between px-3.5 text-[12.5px] uppercase tracking-[0.02em] text-chat-foreground-secondary">
                      <span>Finished</span>
                      <span className="tabular-nums">{finishedSessions.length}</span>
                    </h2>
                    <div className="overflow-hidden rounded-[14px] bg-chat-surface-raised">
                      {finishedSessions.map(renderSessionRow)}
                    </div>
                  </section>
                ) : null}
              </div>
            ) : subview === "activity" && view ? (
              <div data-testid="phone-supervisor-subview" className="flex flex-col gap-3.5">
                <header className="flex min-h-11 items-center gap-2">
                  <div className="-ml-2 flex min-w-0 flex-1 items-center gap-0.5">
                    <button
                      type="button"
                      aria-label="Back to Supervisor"
                      onClick={() => setSubview("home")}
                      className="grid size-11 shrink-0 place-items-center rounded-full text-chat-link transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      <ChevronLeft aria-hidden className="size-6" />
                    </button>
                    <h1 className="min-w-0 truncate text-[20px] font-bold leading-7 tracking-[-0.015em] text-chat-foreground">
                      Done automatically
                    </h1>
                  </div>
                </header>
                {actionError ? (
                  <p role="alert" data-testid="supervisor-panel-error" className="px-1 text-sm text-status-warning">
                    {actionError}
                  </p>
                ) : null}
                {view.handling.length > 0 ? (
                  <section aria-label="In progress" className="flex flex-col gap-1.5">
                    <h2 className="px-3.5 text-[12.5px] uppercase tracking-[0.02em] text-chat-foreground-secondary">In progress</h2>
                    <div className="overflow-hidden rounded-[14px] bg-chat-surface-raised">
                      {view.handling.map((entry, idx) => {
                        const ref = entry.sessionRef;
                        const session = ref ? snapshot?.sessions.find((s) => s.sessionRef === ref) : undefined;
                        return (
                          <div key={entry.id} data-testid="handling-row" className={cn("flex items-center gap-3 px-4 py-3", idx > 0 && INSET_DIVIDER)}>
                            <span className="grid size-6 shrink-0 place-items-center">
                              <StatusGlyph state="working" />
                            </span>
                            <button
                              type="button"
                              onClick={() => {
                                if (ref) actions.openSession(ref);
                              }}
                              className="min-h-11 min-w-0 flex-1 text-left"
                            >
                              <span className="block truncate text-[16px] text-chat-foreground">
                                {session?.title ?? entry.summary}
                              </span>
                              <span className="block text-[13.5px] text-chat-foreground-secondary">{entry.summary}</span>
                            </button>
                            {ref ? (
                              <button
                                type="button"
                                aria-label={`Stop ${session?.title ?? entry.summary}`}
                                onClick={() => void report(actions.stop(ref))}
                                className="inline-flex min-h-11 shrink-0 items-center justify-center rounded-full bg-status-warning-container px-3.5 text-sm font-semibold text-status-warning-on"
                              >
                                Stop
                              </button>
                            ) : null}
                          </div>
                        );
                      })}
                    </div>
                  </section>
                ) : null}
                <section aria-label="Earlier today" className="flex flex-col gap-1.5">
                  <h2 className="px-3.5 text-[12.5px] uppercase tracking-[0.02em] text-chat-foreground-secondary">Earlier today</h2>
                  {view.log.all.length === 0 ? (
                    <p className="rounded-[14px] bg-chat-surface-raised px-4 py-4 text-sm text-chat-foreground-secondary">
                      Nothing handled automatically today.
                    </p>
                  ) : (
                    <ul className="overflow-hidden rounded-[14px] bg-chat-surface-raised">
                      {view.log.all.map((entry, idx) => (
                        <li
                          key={entry.id}
                          data-testid="action-log-line"
                          className={cn("flex items-start gap-3 px-4 py-3", idx > 0 && PLAIN_DIVIDER)}
                        >
                          <StatusGlyph state="done" className="mt-1" />
                          <div className="min-w-0 flex-1">
                            <p className="text-[15.5px] leading-snug text-chat-foreground">
                              {entry.summary}
                              {entry.unverified ? (
                                <span className="ml-1.5 rounded bg-muted px-1.5 py-0.5 text-xs text-muted-foreground">
                                  Unverified
                                </span>
                              ) : null}
                            </p>
                            <p className="mt-0.5 text-xs text-chat-foreground-secondary">
                              {localTimeLabel(entry.createdAtMs)} · {entry.basis}
                            </p>
                          </div>
                          {entry.undoable ? (
                            <button
                              type="button"
                              aria-label={`Undo: ${entry.summary}`}
                              onClick={() => void report(actions.undo(entry.id))}
                              className="inline-flex min-h-11 shrink-0 items-center justify-center rounded-full bg-primary/15 px-3.5 text-sm font-semibold text-chat-link"
                            >
                              Undo
                            </button>
                          ) : null}
                        </li>
                      ))}
                    </ul>
                  )}
                </section>
              </div>
            ) : subview === "rules" && snapshot ? (
              <div data-testid="phone-supervisor-subview" className="flex flex-col gap-3.5">
                <header className="flex min-h-11 items-center gap-2">
                  <div className="-ml-2 flex min-w-0 flex-1 items-center gap-0.5">
                    <button
                      type="button"
                      aria-label="Back to Supervisor"
                      onClick={() => setSubview("home")}
                      className="grid size-11 shrink-0 place-items-center rounded-full text-chat-link transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      <ChevronLeft aria-hidden className="size-6" />
                    </button>
                    <h1 className="min-w-0 truncate text-[20px] font-bold leading-7 tracking-[-0.015em] text-chat-foreground">
                      Rules
                    </h1>
                  </div>
                </header>
                <SupervisorRulesList
                  touch
                  rules={snapshot.rules}
                  onChangeRule={(instruction) => actions.converse(instruction, [])}
                />
              </div>
            ) : null}
          </div>
        </div>
      </main>
      {resume ? (
        <aside aria-label="Open session" className="shrink-0 border-t border-chat-border bg-chat-header">
          <button
            type="button"
            data-testid="mobile-home-resume"
            onClick={resume.onOpen}
            className={cn(ROW_BUTTON, "min-h-11 rounded-none px-4")}
          >
            <span className="min-w-0 flex-1 truncate text-sm">
              <span className="text-chat-foreground-secondary">Back to </span>
              <span className="font-medium text-chat-foreground">{resume.title}</span>
            </span>
            <span className="min-w-0 max-w-[40%] truncate text-xs text-chat-foreground-secondary">
              {resume.subtitle}
            </span>
            <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-secondary" />
          </button>
        </aside>
      ) : null}
    </div>
  );
}
