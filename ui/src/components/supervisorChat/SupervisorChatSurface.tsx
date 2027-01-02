// The supervisor chat: its pane sessions with their state, and the open one in the ordinary pane
// chat. The session's agent, model and effort are picked in the composer; earlier chats are read
// under History. The desktop workspace, the sidebar panel and the phone all render it.
import { Brain, History, Play, Plus, Square } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import { attachLiveVoicePort, getAttachedLiveVoicePort, type LiveVoicePort } from "../../lib/liveVoiceClient";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import type { HarnessView, SupervisorMessageRecord, SupervisorSession } from "../../lib/supervisorChatTypes";
import {
  DEFAULT_PANE_SESSION,
  carryOldDrafts,
  flushHeldMessages,
  originLabel,
  recordsByRow,
  sessionStatusText,
  supervisorMessageNote,
  supervisorPaneFileStaging,
  supervisorPaneIdentity,
  supervisorPaneSession,
  supervisorPaneTransport,
  supervisorHeldCancelText,
  cancelHeldMessage,
  supervisorHeldSentAnywayText,
  useHeldRequestIds,
  useSentDespiteCancel,
  type SupervisorPaneFiles,
} from "../../lib/supervisorPaneChat";
import { isSupervisorConnectionFailure } from "../../lib/supervisorConnection";
import { plainError, type PlainError } from "../../lib/userFacingError";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { setSupervisorChatLink, useSupervisorChatLink } from "../../lib/supervisorChatLink";
import { confirmStopSupervisor, type SupervisorSessionOutcome, type SupervisorSessionVerb } from "../../lib/supervisorSession";
import { SUPERVISOR_SERVED_BY } from "../../remote/chat/composer/draftStorage";
import { appLanguage } from "../../mail/app/i18n/language";
import { ChatDensityProvider } from "../../remote/chat/ChatDensityContext";
import type { DecisionShelfItem } from "../../remote/chat/DockedDecisionShelf";
import type { ComposerSettings } from "../../remote/chat/composer/ComposerSettingPills";
import { DesktopChatPane } from "../DesktopChatPane";
import { SupervisorColumn, SupervisorPane } from "../supervisorPanel/SupervisorFrame";
import { SupervisorReconnecting } from "../supervisorPanel/SupervisorReconnecting";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { modelLabel, pickerHarnesses, resolveEffort } from "./SupervisorModelPicker";
import { SupervisorHistory } from "./SupervisorHistory";
import { SyncedMemoryDrawer } from "./SyncedMemoryDrawer";

/** How often the session list and the open session's message records are read while visible. */
const REFRESH_MS = 3_000;

const LABELS = {
  en: {
    supervisor: "Supervisor", sessions: "Sessions", newSession: "New session", sessionName: "Session",
    history: "History", memory: "Synced memory", model: "Agent and model", close: "Close",
    readOnly: "Read-only view: sending is disabled.",
    via: "from",
    stop: "Stop supervisor", start: "Start supervisor",
  },
  ko: {
    supervisor: "수퍼바이저", sessions: "세션", newSession: "새 세션", sessionName: "세션",
    history: "이전 대화", memory: "동기화된 메모리", model: "에이전트와 모델", close: "닫기",
    readOnly: "읽기 전용입니다. 보낼 수 없습니다.",
    via: "출처",
    stop: "수퍼바이저 중지", start: "수퍼바이저 시작",
  },
} as const;

export type SupervisorChatSurfaceProps = {
  readonly client: SupervisorChatClient;
  readonly variant: "desktop" | "mobile";
  /** Opens History on this earlier chat (a chat link). */
  readonly threadId?: string | null;
  readonly onThreadChange?: (threadId: string | null) => void;
  /** Names the open session for chrome outside the surface. */
  readonly onTitleChange?: (title: string) => void;
  readonly voicePort?: VoiceCallPort | null;
  /** Optional active terminal/chat session context forwarded to Live Voice V2. */
  readonly activeSessionRef?: string | null;
  readonly activeSessionTitle?: string | null;
  /** The paired computer serving the bot; unpairing it removes the drafts and held messages. */
  readonly hostId?: string;
  /** The surface around the chat has lost the supervisor; the chat finds out on its own too. */
  readonly reconnecting?: boolean;
  /** Last error from the surrounding surface while reconnecting; update/pair refusals show an action instead of a spinner. */
  readonly reconnectingError?: unknown;
  readonly readOnly?: boolean;
  /** Supervisor events (questions, live handling, automatic actions) merged into the feed by time. */
  readonly feed?: readonly ChatFeedEntry[];
  /** Desktop: the top of the session column. */
  readonly sidebarHeader?: ReactNode;
  readonly headerActions?: ReactNode;
  readonly banner?: ReactNode;
  /** Drawn where the open chat would be (loading, setup, automations); the sessions and header stay. */
  readonly pane?: ReactNode;
  /** A session or History was picked while `pane` covers the chat. Must be stable. */
  readonly onShowChat?: () => void;
  /** Desktop: room left of the session column's header for the window controls. */
  readonly sidebarInsetPx?: number;
  readonly decisionItems?: readonly DecisionShelfItem[];
  readonly active?: boolean;
  /** A narrow mount: the sessions are a row above the chat instead of a column. */
  readonly compact?: boolean;
  readonly onOpenFile?: (path: string, line?: number) => void;
  readonly onOpenExternal?: (url: string, meta?: { readonly shiftKey?: boolean; readonly modifierKey?: boolean }) => void;
  /**
   * Shows a session's pane on this computer by its `local:<daemon session>` ref. Given only where
   * the holder is this computer; the terminal-only card then offers "Open terminal".
   */
  readonly onOpenSession?: (sessionRef: string) => void;
  /** The owner's Stop and Start of the supervisor's own session; absent where he never can, null while he cannot now. */
  readonly supervisorSession?: ((verb: SupervisorSessionVerb) => Promise<SupervisorSessionOutcome>) | null;
  readonly className?: string;
};

/** One supervisor event drawn in the feed at its time. */
export type ChatFeedEntry = {
  readonly key: string;
  readonly atMs: number;
  readonly node: ReactNode;
  /** Still open (a question, a live retry): shown in every session. */
  readonly open?: boolean;
};

const EMPTY_FEED: readonly ChatFeedEntry[] = [];

/** The session each bot's chat showed last, so returning to it keeps the place. */
const lastSession = new Map<string, string>();

/** Forgets the place kept per bot; tests start from the default session. */
export function resetSupervisorChatPlacesForTest(): void {
  lastSession.clear();
}

/** The list row's status: the state, and for a session that does not run, the holder's reason. */
export function sessionReasonText(session: SupervisorSession, language: "en" | "ko"): string {
  const status = sessionStatusText(session, language);
  const reason = session.state !== "live" && session.state !== "stopped" ? session.lastError?.trim() : "";
  return reason ? `${status}: ${reason}` : status;
}

export function SupervisorChatSurface({
  client,
  variant,
  threadId: routed,
  onThreadChange,
  onTitleChange,
  voicePort = null,
  activeSessionRef,
  activeSessionTitle,
  hostId,
  reconnecting = false,
  reconnectingError,
  readOnly = false,
  feed = EMPTY_FEED,
  sidebarHeader,
  headerActions,
  banner,
  pane,
  onShowChat,
  sidebarInsetPx = 0,
  decisionItems,
  active = true,
  compact = false,
  onOpenFile,
  onOpenExternal,
  onOpenSession,
  supervisorSession,
  className,
}: SupervisorChatSurfaceProps) {
  const mobile = variant === "mobile";
  const language = appLanguage();
  const labels = LABELS[language];
  const [sessions, setSessions] = useState<readonly SupervisorSession[]>([]);
  const clicked = useSupervisorChatLink();
  const threadId = clicked ?? routed;
  const linked = threadId?.startsWith("pane:") ? threadId.slice(5).split("/") : null;
  const [selected, setSelected] = useState(linked?.[0] ?? lastSession.get(client.botId ?? "default") ?? DEFAULT_PANE_SESSION);
  useEffect(() => void lastSession.set(client.botId ?? "default", selected), [client.botId, selected]);
  const [focusRequest, setFocusRequest] = useState(linked?.[1] ?? null);
  const [records, setRecords] = useState<readonly SupervisorMessageRecord[]>([]);
  const [files, setFiles] = useState<SupervisorPaneFiles>("away");
  const [error, setError] = useState<PlainError | string | null>(null);
  // The last read of the sessions, or of the open one's transcript, got no answer. Both are asked again on a timer.
  const [unanswered, setUnanswered] = useState(false);
  const [unansweredError, setUnansweredError] = useState<unknown>(null);
  const [transcriptLost, setTranscriptLost] = useState(false);
  const away = reconnecting || unanswered;
  const spinning = away || transcriptLost;
  const spinError = reconnectingError ?? unansweredError;
  /** What a refused request says. One that only lost the supervisor says nothing: the spinner does. */
  const refuse = useCallback(
    (refused: { readonly code: string; readonly message: string; readonly details?: unknown }, lead?: string) => {
      if (isSupervisorConnectionFailure(refused)) {
        setUnansweredError(refused);
        setUnanswered(true);
      } else {
        setError(
          plainError(
            refused,
            lead ?? "The supervisor couldn't do that.",
          ),
        );
      }
    },
    [],
  );
  const [refresh, setRefresh] = useState(0);
  const [historyOpen, setHistoryOpen] = useState(Boolean(threadId) && linked === null);
  const [memoryOpen, setMemoryOpen] = useState(false);
  const [harnesses, setHarnesses] = useState<readonly HarnessView[]>([]);
  const [answered, setAnswered] = useState(false);
  const activeSessionRefCurrent = useRef(activeSessionRef ?? null);
  activeSessionRefCurrent.current = activeSessionRef ?? null;
  const activeSessionTitleCurrent = useRef(activeSessionTitle ?? null);
  activeSessionTitleCurrent.current = activeSessionTitle ?? null;
  const contextualVoicePort = useMemo<VoiceCallPort | null>(() => {
    if (!voicePort) return null;
    const attached = getAttachedLiveVoicePort(voicePort);
    if (!attached) return voicePort;
    const wrappedPort: VoiceCallPort = { ...voicePort };
    const wrappedLive: LiveVoicePort = {
      ...attached,
      startSession: (request = {}) =>
        attached.startSession({
          ...(activeSessionRefCurrent.current ? { activeSessionRef: activeSessionRefCurrent.current } : {}),
          ...(activeSessionTitleCurrent.current ? { activeSessionTitle: activeSessionTitleCurrent.current } : {}),
          ...request,
        }),
    };
    return attachLiveVoicePort(wrappedPort, wrappedLive);
  }, [voicePort]);

  useEffect(() => {
    if (!threadId) return;
    if (threadId.startsWith("pane:")) {
      const [session, message] = threadId.slice(5).split("/");
      setSelected(session!);
      setFocusRequest(message ?? null);
    }
    setHistoryOpen(!threadId.startsWith("pane:"));
    onShowChat?.();
    // A click is used once: the next one may name the same chat again.
    if (threadId === clicked) queueMicrotask(() => setSupervisorChatLink(null));
  }, [clicked, onShowChat, threadId]);

  useEffect(() => {
    if (!active) return;
    let live = true;
    const read = async () => {
      const [list, sent] = await Promise.all([client.supervisorSessions(), client.supervisorMessages(selected)]);
      if (!live) return;
      if (list.ok) {
        setAnswered(true);
        setSessions(list.value.sessions);
        const next = list.value.files ?? "older";
        setFiles((prev) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next));
        await flushHeldMessages(client);
      } else {
        setFiles("away");
      }
      if (sent.ok) setRecords(sent.value.messages);
      const failed = !list.ok ? list.error : !sent.ok ? sent.error : null;
      // Only a device that may not read says so: any other failed read is made again until it lands.
      const refused = failed !== null && (failed.code === "FORBIDDEN" || failed.code === "UNAUTHORIZED");
      setUnansweredError(failed !== null && !refused ? failed : null);
      setUnanswered(failed !== null && !refused);
      setError(
        refused
          ? plainError(failed, "Couldn't open supervisor chat.")
          : null,
      );
    };
    setRecords([]);
    void read();
    const timer = setInterval(() => void read(), REFRESH_MS);
    return () => {
      live = false;
      clearInterval(timer);
    };
  }, [active, client, refresh, selected]);

  const current = sessions.find((session) => session.session === selected) ?? null;
  useEffect(() => {
    // Asked while the holder answers: otherwise it would only fail with everything else.
    if (!answered || away) return;
    let live = true;
    void client.listHarnesses().then((result) => {
      if (!live) return;
      if (result.ok) setHarnesses(result.value.harnesses);
      else refuse(result.error, "Couldn't load the available agents.");
    });
    return () => {
      live = false;
    };
    // `away`: the list is asked for again once the supervisor is back.
  }, [answered, away, client, hostId, refuse]);
  const identity = useMemo(() => supervisorPaneIdentity(client.botId), [client.botId]);
  useEffect(() => {
    if (hostId) window.localStorage.setItem(`${SUPERVISOR_SERVED_BY}${client.botId ?? "default"}`, hostId);
  }, [client.botId, hostId]);
  useEffect(() => carryOldDrafts(window.localStorage, client.botId), [client.botId]);
  const transport = useMemo(() => supervisorPaneTransport(client, selected, language), [client, selected, language]);
  const agent = current?.current.agent ?? null;
  const paneSession = useMemo(() => supervisorPaneSession(selected, agent), [agent, selected]);
  // Every client stages its files on the holder, through the session's own pane requests.
  const ownSession = current ? current.kind === "owner" : selected === DEFAULT_PANE_SESSION;
  const filesNow: SupervisorPaneFiles = away ? "away" : files;
  const fileStaging = useMemo(
    () => (readOnly || !ownSession ? undefined : supervisorPaneFileStaging(client, selected, filesNow, language, hostId ?? client.computer ?? null)),
    [client, filesNow, hostId, language, ownSession, readOnly, selected],
  );

  const heldIds = useHeldRequestIds(client.botId, selected);
  const [cancelledHeld, setCancelledHeld] = useState<ReadonlySet<string>>(() => new Set());
  // A cancel that came too late: the holder already took the message, so it is shown as sent.
  const sentAnyway = useSentDespiteCancel();
  const decorate = useCallback(
    <Row extends { readonly id: string; readonly role: string; readonly content: string; readonly requestIds?: readonly string[]; readonly timestamp?: number | string }>(
      rows: readonly Row[],
    ) => {
      const sent = recordsByRow(rows, records);
      const origin = (record: SupervisorMessageRecord) => {
        const note = supervisorMessageNote(record, language);
        return (
          <span
            key={record.requestId}
            data-testid="chat-message-origin"
            ref={record.requestId === focusRequest ? (node) => node?.scrollIntoView?.({ block: "center" }) : undefined}
          >
            {labels.via} {originLabel(record.origin.surface)}
            {note ? ` · ${note}` : ""}
          </span>
        );
      };
      const held = (shown: Row) => (shown.id.startsWith("pending-") ? shown.id.slice("pending-".length) : null);
      const labelled = rows.filter((shown) => {
        const id = held(shown) ?? "";
        return !cancelledHeld.has(id) || sentAnyway.has(id);
      }).map((shown) => {
        // A message held on this device has not left it: it reads as being sent and can still be
        // cancelled here.
        const heldId = held(shown);
        const row = heldId !== null && heldIds.has(heldId)
          ? {
              ...shown,
              // The holder never took it, even though this device accepted it.
              pending: true,
              footerSlot: (
                <button
                  type="button"
                  data-testid="chat-held-cancel"
                  onClick={() => {
                    cancelHeldMessage(client, heldId);
                    setCancelledHeld((now) => new Set([...now, heldId]));
                  }}
                  className="min-h-8 rounded-md px-2 text-xs text-chat-foreground-secondary underline-offset-2 hover:text-chat-foreground hover:underline"
                >
                  {supervisorHeldCancelText(language)}
                </button>
              ),
            }
          : heldId !== null && sentAnyway.has(heldId)
            ? {
                ...shown,
                footerSlot: (
                  <span data-testid="chat-held-sent-anyway" className="self-end px-1 text-[11px] text-chat-foreground-secondary">
                    {supervisorHeldSentAnywayText(language)}
                  </span>
                ),
              }
            : shown;
        const mine = sent.get(row.id);
        if (!mine) return row;
        return {
          ...row,
          footerSlot: <span className="flex flex-col self-end px-1 text-[11px] text-chat-foreground-secondary">{mine.map(origin)}</span>,
        };
      });
      // A message that failed (or may have run) before the pane typed it has no row of its own:
      // it is drawn here with its reason, so it never just disappears.
      const shown = new Set([...sent.values()].flat().map((record) => record.requestId));
      const unsent: ChatFeedEntry[] = records
        .filter((record) => (record.state === "failed" || record.state === "uncertain") && !shown.has(record.requestId))
        .map((record) => ({
          key: `unsent:${record.requestId}`,
          atMs: record.acceptedAt ? Date.parse(record.acceptedAt) : Number.MAX_SAFE_INTEGER,
          open: true,
          node: (
            <div data-testid="chat-message-unsent" className="flex flex-col items-end gap-1 px-1">
              <p className="line-clamp-3 max-w-[80%] whitespace-pre-wrap rounded-2xl bg-chat-surface-raised px-3 py-2 text-[13px] text-chat-foreground-secondary">
                {record.text}
              </p>
              <span className="text-[11px] text-chat-foreground-secondary">{origin(record)}</span>
            </div>
          ),
        }));
      const entries = unsent.length === 0 ? feed : [...feed, ...unsent];
      if (entries.length === 0) return labelled;
      const at = (value: number | string | undefined) => (typeof value === "string" ? Date.parse(value) : (value ?? Number.MAX_SAFE_INTEGER));
      const since = at(rows[0]?.timestamp);
      const events = entries
        .filter((entry) => entry.open || entry.atMs >= since)
        .sort((a, b) => a.atMs - b.atMs);
      const merged: (Row | { id: string; role: "system"; content: string; customContent: ReactNode })[] = [];
      let next = 0;
      for (const row of labelled) {
        while (next < events.length && events[next]!.atMs < at(row.timestamp)) {
          const event = events[next++]!;
          merged.push({ id: `feed:${event.key}`, role: "system", content: "", customContent: event.node });
        }
        merged.push(row);
      }
      for (const event of events.slice(next)) {
        merged.push({ id: `feed:${event.key}`, role: "system", content: "", customContent: event.node });
      }
      return merged as Row[];
    },
    [cancelledHeld, client, feed, focusRequest, heldIds, labels, language, records, sentAnyway],
  );

  const openSession = async () => {
    const result = await client.supervisorOpenSession(`${labels.sessionName} ${sessions.filter((s) => s.kind === "owner").length + 1}`);
    if (!result.ok) return refuse(result.error, "Couldn't open a new session.");
    setSelected(result.value.session);
    onShowChat?.();
    setRefresh((value) => value + 1);
  };

  const choose = async (next: { agent: string; model: string | null; effort: string | null }) => {
    const result = await client.supervisorChoose(selected, next);
    if (!result.ok) return refuse(result.error, "Couldn't change the agent or model.");
    setRefresh((value) => value + 1);
  };

  const core = harnesses.find((harness) => harness.core) ?? null;
  const offered = core ? pickerHarnesses(core) : harnesses.flatMap((harness) => pickerHarnesses(harness));
  const wanted = current?.wanted ?? null;
  const harness = offered.find((item) => item.id === wanted?.agent) ?? offered[0] ?? null;
  const model = harness?.models.find((item) => item.id === wanted?.model) ?? null;
  const effort = resolveEffort(model, wanted?.effort ?? null);

  const composerSettings: ComposerSettings | undefined = harness
    ? {
        model: {
          harnesses: offered,
          harnessId: harness.id,
          modelId: wanted?.model ?? null,
          modelName: model ? modelLabel(model) : null,
          logo: agent ?? harness.id,
          label: labels.model,
          placeholder: `${harness.label} default`,
          onSelect: (agentId, modelId) => void choose({ agent: agentId, model: modelId, effort: null }),
          effort,
          onEffortChange: (value) => void choose({ agent: harness.id, model: wanted?.model ?? null, effort: value }),
        },
      }
    : undefined;

  const rows: readonly { session: string; title: string; status: string }[] = [
    ...(sessions.some((session) => session.session === DEFAULT_PANE_SESSION)
      ? []
      : [{ session: DEFAULT_PANE_SESSION, title: labels.supervisor, status: "" }]),
    ...sessions.map((session) => ({
      session: session.session,
      title: session.session === DEFAULT_PANE_SESSION ? labels.supervisor : session.title,
      // A session that does not run says why (no agent, no owner, the start error), not only its state.
      status: sessionReasonText(session, language),
    })),
  ];
  const touch = mobile && "min-h-11";
  const title = rows.find((row) => row.session === selected)?.title ?? labels.supervisor;
  useEffect(() => onTitleChange?.(title), [onTitleChange, title]);

  const list = (
    <ul
      data-testid="chat-session-list"
      aria-label={labels.sessions}
      className={cn("flex min-w-0 gap-0.5", compact || mobile ? "overflow-x-auto" : "flex-col")}
    >
      {rows.map((row) => (
        <li key={row.session} className="shrink-0">
          <button
            type="button"
            data-testid="chat-session-row"
            data-session={row.session}
            aria-current={row.session === selected ? "true" : undefined}
            onClick={() => {
              setSelected(row.session);
              onShowChat?.();
            }}
            className={cn(
              "flex w-full max-w-60 min-w-0 flex-col rounded-md px-2.5 py-1 text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              touch,
              row.session === selected
                ? "bg-chat-surface-raised font-medium text-chat-foreground"
                : "text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground",
            )}
          >
            <span className="w-full truncate text-[13px]">{row.title}</span>
            {/* The line is kept before the status is known, so the list does not grow when it lands. */}
            <span title={row.status || undefined} className="min-h-[1lh] w-full truncate text-[11px] text-chat-foreground-tertiary">{row.status}</span>
          </button>
        </li>
      ))}
    </ul>
  );

  const newSessionButton = (
    <Button
      type="button"
      size="sm"
      variant="outline"
      data-testid="chat-new-session"
      disabled={readOnly || away || !active}
      onClick={() => void openSession()}
      className={cn("shrink-0 gap-1.5", touch)}
    >
      <Plus aria-hidden className="size-4" />
      {labels.newSession}
    </Button>
  );

  const iconButton = (testId: string, label: string, icon: ReactNode, onClick: () => void, disabled = !active) => (
    <Button
      type="button"
      size="sm"
      variant="ghost"
      data-testid={testId}
      aria-label={label}
      title={label}
      disabled={disabled}
      onClick={onClick}
      className={cn("shrink-0 px-2", mobile && "min-h-11 min-w-11")}
    >
      {icon}
    </Button>
  );

  // The supervisor's own session: Stop while it runs or starts, Start once it stopped or cannot start.
  const stopped = current !== null && (current.state === "stopped" || current.state === "failing" || current.state === "refused");
  const runSupervisorSession = async (verb: SupervisorSessionVerb) => {
    if (!supervisorSession) return;
    if (verb === "stop" && !(await confirmStopSupervisor())) return;
    const outcome = await supervisorSession(verb);
    if (!outcome.ok) {
      refuse(
        outcome.error,
        verb === "stop"
          ? "Couldn't stop the supervisor."
          : "Couldn't start the supervisor.",
      );
    }
    setRefresh((value) => value + 1);
  };

  const paneActions = (
    <>
      {iconButton("chat-history-button", labels.history, <History aria-hidden className="size-4" />, () => {
        setHistoryOpen(true);
        onShowChat?.();
      })}
      {iconButton("chat-memory-button", labels.memory, <Brain aria-hidden className="size-4" />, () => setMemoryOpen(true))}
      {supervisorSession !== undefined && selected === DEFAULT_PANE_SESSION
        ? stopped
          ? iconButton("chat-start-supervisor", labels.start, <Play aria-hidden className="size-4" />, () => void runSupervisorSession("start"), !supervisorSession || !active)
          : iconButton("chat-stop-supervisor", labels.stop, <Square aria-hidden className="size-4" />, () => void runSupervisorSession("stop"), !supervisorSession || !current || !active)
        : null}
      {headerActions}
    </>
  );

  const lines =
    banner || error || readOnly ? (
      <div className="flex flex-col gap-1 px-3 py-1.5 text-xs">
        {banner}
        {readOnly ? <p role="status" data-testid="chat-readonly" className="text-chat-foreground-secondary">{labels.readOnly}</p> : null}
        {error ? <ErrorNote error={error} data-testid="chat-session-error" className="text-chat-danger" /> : null}
      </div>
    ) : null;
  // The spinner comes and goes by itself, so it floats over the feed instead of pushing it down.
  // An empty chat has it in its middle instead.
  const notes =
    lines || spinning ? (
      <>
        {lines}
        {spinning ? (
          <div className="pointer-events-none relative z-10 h-0 group-has-[[data-chat-reconnecting]]/supervisor:hidden">
            <SupervisorReconnecting className="pointer-events-auto absolute left-1/2 top-2 -translate-x-1/2 rounded-full border border-chat-border bg-chat-surface-raised px-3 py-1 shadow-sm" error={spinError} />
          </div>
        ) : null}
      </>
    ) : undefined;

  if (historyOpen && !pane) {
    return (
      <div className={cn("flex h-full min-h-0 min-w-0 flex-1", className)}>
        <SupervisorHistory
          client={client}
          variant={variant}
          threadId={threadId}
          onThreadChange={onThreadChange}
          onClose={() => {
            setHistoryOpen(false);
            onThreadChange?.(null);
          }}
          onOpenFile={onOpenFile}
          onOpenExternal={onOpenExternal}
        />
      </div>
    );
  }

  const column = !mobile && !compact;
  return (
    <ChatDensityProvider value={variant}>
      <section
        data-testid="supervisor-chat-surface"
        data-variant={variant}
        aria-label={labels.supervisor}
        className={cn("group/supervisor flex h-full min-h-0 min-w-0 flex-1 text-chat-foreground", !column && "flex-col", className)}
      >
        {column ? (
          <SupervisorColumn insetPx={sidebarInsetPx} header={sidebarHeader}>
            {newSessionButton}
            <div className="min-h-0 flex-1 overflow-y-auto scrollbar-sleek">{list}</div>
          </SupervisorColumn>
        ) : (
          <div className="flex shrink-0 flex-col gap-1 border-b border-chat-border px-2 py-1.5">
            {sidebarHeader}
            <div className="flex items-center gap-1.5">
              <div className="min-w-0 flex-1">{list}</div>
              {newSessionButton}
            </div>
          </div>
        )}
        {pane ? (
          <SupervisorPane title={title} actions={paneActions} notes={lines}>{pane}</SupervisorPane>
        ) : (
          <div className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen">
            <DesktopChatPane
              key={selected}
              session={paneSession}
              // The hub reads its sessions itself; the agent's name may not be known yet.
              readsWithoutAgent
              visible
              active={active}
              transport={transport}
              identity={identity}
              title={title}
              onViewTerminal={onOpenSession && current?.terminalSession ? () => onOpenSession(`local:${current.terminalSession}`) : undefined}
              voicePort={readOnly ? null : contextualVoicePort}
              activityState={current?.activity === "working" ? "working" : null}
              headerActions={paneActions}
              composerSettings={composerSettings}
              banner={notes}
              emptyState={
                // While the supervisor is away an empty transcript means "not read", not "a new chat".
                spinning ? (
                  <div data-testid="chat-empty-state" data-chat-reconnecting className="flex flex-1">
                    <SupervisorReconnecting fill error={spinError} />
                  </div>
                ) : undefined
              }
              onReconnecting={setTranscriptLost}
              decisionCards={decisionItems}
              decorateMessages={decorate}
              readOnly={readOnly || (current !== null && current.kind !== "owner")}
              fileStaging={fileStaging}
              onOpenFile={onOpenFile}
              onOpenExternal={onOpenExternal}
            />
          </div>
        )}
        <SyncedMemoryDrawer client={client} open={memoryOpen} onOpenChange={setMemoryOpen} threadId={null} variant={variant} />
      </section>
    </ChatDensityProvider>
  );
}
