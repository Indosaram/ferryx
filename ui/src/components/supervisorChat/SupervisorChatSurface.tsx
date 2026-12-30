// The supervisor chat: its pane sessions with their state, and the open one in the ordinary pane
// chat. The session's agent, model and effort are picked in the header; earlier chats are read
// under History. The desktop workspace, the sidebar panel and the phone all render it.
import { Brain, History, Play, Plus, Square } from "lucide-react";
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import type { HarnessView, SupervisorMessageRecord, SupervisorSession } from "../../lib/supervisorChatTypes";
import { readModelFavorites, writeModelFavorites } from "../../lib/supervisorModelFavorites";
import {
  DEFAULT_PANE_SESSION,
  carryOldDrafts,
  flushHeldMessages,
  holderLacksPaneChat,
  originLabel,
  recordsByRow,
  sessionStatusText,
  supervisorMessageNote,
  supervisorPaneFileStaging,
  supervisorPaneIdentity,
  supervisorPaneSession,
  supervisorPaneTransport,
  supervisorHolderOutdatedText,
  supervisorHolderAwayText,
  supervisorHeldBubbleText,
  supervisorHeldCancelText,
  cancelHeldMessage,
  supervisorHeldSentAnywayText,
  useHeldRequestIds,
  useSentDespiteCancel,
  type SupervisorPaneFiles,
} from "../../lib/supervisorPaneChat";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { setSupervisorChatLink, useSupervisorChatLink } from "../../lib/supervisorChatLink";
import { confirmStopSupervisor, type SupervisorSessionOutcome, type SupervisorSessionVerb } from "../../lib/supervisorSession";
import { SUPERVISOR_SERVED_BY } from "../../remote/chat/composer/draftStorage";
import { resolveMailLanguage } from "../../mail/app/i18n/language";
import { ChatDensityProvider } from "../../remote/chat/ChatDensityContext";
import type { DecisionShelfItem } from "../../remote/chat/DockedDecisionShelf";
import { MobileSheet } from "../../remote/chat/MobileSheet";
import { DesktopChatPane } from "../DesktopChatPane";
import { Button } from "../ui/button";
import {
  HarnessLogo,
  modelLabel,
  pickerHarnesses,
  resolveEffort,
  SupervisorModelPicker,
} from "./SupervisorModelPicker";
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
    awayEmpty: "Nothing to show until the supervisor's computer answers. What you send now is kept on this device and delivered when it returns.",
    stop: "Stop supervisor", start: "Start supervisor",
  },
  ko: {
    supervisor: "수퍼바이저", sessions: "세션", newSession: "새 세션", sessionName: "세션",
    history: "이전 대화", memory: "동기화된 메모리", model: "에이전트와 모델", close: "닫기",
    readOnly: "읽기 전용입니다. 보낼 수 없습니다.",
    via: "출처",
    awayEmpty: "수퍼바이저 컴퓨터가 응답할 때까지 표시할 내용이 없습니다. 지금 보내는 메시지는 이 기기에 보관했다가 연결되면 전달합니다.",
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
  /** The paired computer serving the bot; unpairing it removes the drafts and held messages. */
  readonly hostId?: string;
  /** Set while the supervisor holder is unreachable. */
  readonly holderUnavailableReason?: string | null;
  readonly readOnly?: boolean;
  /** Supervisor events (questions, live handling, automatic actions) merged into the feed by time. */
  readonly feed?: readonly ChatFeedEntry[];
  /** Desktop: the top of the session column. */
  readonly sidebarHeader?: ReactNode;
  readonly headerActions?: ReactNode;
  readonly banner?: ReactNode;
  /** Desktop: room left of the session column's header for the window controls. */
  readonly sidebarInsetPx?: number;
  readonly decisionItems?: readonly DecisionShelfItem[];
  readonly active?: boolean;
  /** A narrow mount: the sessions are a row above the chat instead of a column. */
  readonly compact?: boolean;
  readonly onOpenFile?: (path: string, line?: number) => void;
  readonly onOpenExternal?: (url: string) => void;
  /**
   * Shows a session's pane on this computer by its `local:<daemon session>` ref. Given only where
   * the holder is this computer; the terminal-only card then offers "Open terminal".
   */
  readonly onOpenSession?: (sessionRef: string) => void;
  /** The owner's Stop and Start of the supervisor's own session; absent where he cannot. */
  readonly supervisorSession?: (verb: SupervisorSessionVerb) => Promise<SupervisorSessionOutcome>;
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
  hostId,
  holderUnavailableReason = null,
  readOnly = false,
  feed = EMPTY_FEED,
  sidebarHeader,
  headerActions,
  banner,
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
  const language = resolveMailLanguage();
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
  const [error, setError] = useState<string | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [historyOpen, setHistoryOpen] = useState(Boolean(threadId) && linked === null);
  const [memoryOpen, setMemoryOpen] = useState(false);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [harnesses, setHarnesses] = useState<readonly HarnessView[]>([]);
  const [favorites, setFavorites] = useState<readonly string[]>(readModelFavorites);

  useEffect(() => {
    if (!threadId) return;
    if (threadId.startsWith("pane:")) {
      const [session, message] = threadId.slice(5).split("/");
      setSelected(session!);
      setFocusRequest(message ?? null);
    }
    setHistoryOpen(!threadId.startsWith("pane:"));
    // A click is used once: the next one may name the same chat again.
    if (threadId === clicked) queueMicrotask(() => setSupervisorChatLink(null));
  }, [clicked, threadId]);

  useEffect(() => {
    if (!active) return;
    let live = true;
    const read = async () => {
      const [list, sent] = await Promise.all([client.supervisorSessions(), client.supervisorMessages(selected)]);
      if (!live) return;
      // A holder older than pane sessions has no route for them: retrying cannot help, updating it does.
      const outdated = !list.ok && holderLacksPaneChat(list.error);
      if (list.ok) {
        setSessions(list.value.sessions);
        const next = list.value.files ?? "older";
        setFiles((prev) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next));
        await flushHeldMessages(client, language);
      } else {
        setFiles(outdated ? "older" : "away");
      }
      if (sent.ok) setRecords(sent.value.messages);
      setError(outdated ? supervisorHolderOutdatedText(language) : !list.ok ? list.error.message : !sent.ok ? sent.error.message : null);
    };
    setRecords([]);
    void read();
    const timer = setInterval(() => void read(), REFRESH_MS);
    return () => {
      live = false;
      clearInterval(timer);
    };
  }, [active, client, language, refresh, selected]);

  useEffect(() => {
    if (!pickerOpen) return;
    let live = true;
    void client.listHarnesses().then((result) => {
      if (!live) return;
      if (result.ok) setHarnesses(result.value.harnesses);
      else setError(result.error.message);
    });
    return () => {
      live = false;
    };
  }, [client, pickerOpen]);

  const current = sessions.find((session) => session.session === selected) ?? null;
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
  const filesNow: SupervisorPaneFiles = holderUnavailableReason !== null ? "away" : files;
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
        // A message held on this device has not left it: its bubble says so instead of "Sending…",
        // and it can still be cancelled here.
        const heldId = held(shown);
        const row = heldId !== null && heldIds.has(heldId)
          ? {
              ...shown,
              // The holder never took it, even though this device accepted it.
              pending: true,
              pendingLabel: supervisorHeldBubbleText(language),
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
    if (!result.ok) return setError(result.error.message);
    setSelected(result.value.session);
    setRefresh((value) => value + 1);
  };

  const choose = async (next: { agent: string; model: string | null; effort: string | null }) => {
    const result = await client.supervisorChoose(selected, next);
    if (!result.ok) return setError(result.error.message);
    setRefresh((value) => value + 1);
  };

  const core = harnesses.find((harness) => harness.core) ?? null;
  const offered = core ? pickerHarnesses(core) : harnesses.flatMap((harness) => pickerHarnesses(harness));
  const wanted = current?.wanted ?? null;
  const harness = offered.find((item) => item.id === wanted?.agent) ?? offered[0] ?? null;
  const model = harness?.models.find((item) => item.id === wanted?.model) ?? null;
  const effort = resolveEffort(model, wanted?.effort ?? null);

  const picker = harness ? (
    <SupervisorModelPicker
      harnesses={offered}
      selectedHarnessId={harness.id}
      selectedModelId={wanted?.model ?? null}
      onSelect={(agentId, modelId) => void choose({ agent: agentId, model: modelId, effort: null })}
      effort={effort}
      onEffortChange={(value) => void choose({ agent: harness.id, model: wanted?.model ?? null, effort: value })}
      notice={null}
      favorites={favorites}
      onToggleFavorite={(key) => {
        const next = favorites.includes(key) ? favorites.filter((item) => item !== key) : [...favorites, key];
        setFavorites(next);
        writeModelFavorites(next);
      }}
      mobile={mobile}
    />
  ) : null;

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
            onClick={() => setSelected(row.session)}
            className={cn(
              "flex w-full max-w-60 min-w-0 flex-col rounded-md px-2.5 py-1 text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              touch,
              row.session === selected
                ? "bg-chat-surface-raised font-medium text-chat-foreground"
                : "text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground",
            )}
          >
            <span className="w-full truncate text-[13px]">{row.title}</span>
            {row.status ? <span title={row.status} className="w-full truncate text-[11px] text-chat-foreground-tertiary">{row.status}</span> : null}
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
      disabled={readOnly || holderUnavailableReason !== null}
      onClick={() => void openSession()}
      className={cn("shrink-0 gap-1.5", touch)}
    >
      <Plus aria-hidden className="size-4" />
      {labels.newSession}
    </Button>
  );

  const iconButton = (testId: string, label: string, icon: ReactNode, onClick: () => void) => (
    <Button
      type="button"
      size="sm"
      variant="ghost"
      data-testid={testId}
      aria-label={label}
      title={label}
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
    if (!outcome.ok) setError(outcome.error.message);
    setRefresh((value) => value + 1);
  };

  const paneActions = (
    <>
      <span className="relative">
        {iconButton(
          "chat-model-chip",
          labels.model,
          <span className="flex items-center gap-1.5">
            <HarnessLogo logo={agent ?? ""} className="size-4" />
            {mobile || compact ? null : <span className="max-w-40 truncate text-xs">{model ? modelLabel(model) : (wanted?.model ?? agent ?? labels.model)}</span>}
          </span>,
          () => setPickerOpen((open) => !open),
        )}
        {pickerOpen && !mobile ? (
          <div data-slot="popover-popup" data-native-terminal-yield="off" className="absolute right-0 top-full z-40 mt-1 w-[min(406px,80vw)]">
            {picker}
          </div>
        ) : null}
      </span>
      {iconButton("chat-history-button", labels.history, <History aria-hidden className="size-4" />, () => setHistoryOpen(true))}
      {iconButton("chat-memory-button", labels.memory, <Brain aria-hidden className="size-4" />, () => setMemoryOpen(true))}
      {supervisorSession && selected === DEFAULT_PANE_SESSION && current
        ? stopped
          ? iconButton("chat-start-supervisor", labels.start, <Play aria-hidden className="size-4" />, () => void runSupervisorSession("start"))
          : iconButton("chat-stop-supervisor", labels.stop, <Square aria-hidden className="size-4" />, () => void runSupervisorSession("stop"))
        : null}
      {headerActions}
    </>
  );

  const notes =
    banner || error || holderUnavailableReason || readOnly ? (
      <div className="flex flex-col gap-1 px-3 py-1.5 text-xs">
        {banner}
        {holderUnavailableReason ? <p role="status" className="text-chat-foreground-secondary">{holderUnavailableReason}</p> : null}
        {holderUnavailableReason ? <p role="status" data-testid="chat-held-on-device" className="text-chat-foreground-secondary">{supervisorHolderAwayText(language)}</p> : null}
        {readOnly ? <p role="status" data-testid="chat-readonly" className="text-chat-foreground-secondary">{labels.readOnly}</p> : null}
        {error ? <p role="alert" data-testid="chat-session-error" className="text-chat-danger">{error}</p> : null}
      </div>
    ) : undefined;

  if (historyOpen) {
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
        className={cn("flex h-full min-h-0 min-w-0 flex-1 text-chat-foreground", !column && "flex-col", className)}
      >
        {column ? (
          <aside className="flex w-[232px] shrink-0 flex-col gap-2 border-r border-chat-border bg-worktree-sidebar px-2 pb-3">
            <div data-tauri-drag-region="true" className="shrink-0 pt-2.5" style={{ paddingLeft: sidebarInsetPx + "px" }}>
              {sidebarHeader}
            </div>
            {newSessionButton}
            <div className="min-h-0 flex-1 overflow-y-auto scrollbar-sleek">{list}</div>
          </aside>
        ) : (
          <div className="flex shrink-0 flex-col gap-1 border-b border-chat-border px-2 py-1.5">
            {sidebarHeader}
            <div className="flex items-center gap-1.5">
              <div className="min-w-0 flex-1">{list}</div>
              {newSessionButton}
            </div>
          </div>
        )}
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
            voicePort={readOnly ? null : voicePort}
            activityState={current?.activity === "working" ? "working" : null}
            headerActions={paneActions}
            banner={notes}
            emptyState={
              // While the holder is away an empty transcript means "not read", not "a new chat":
              // the hero would ask what to build under a note that the last messages are shown.
              holderUnavailableReason !== null ? (
                <div data-testid="chat-empty-state" className="flex flex-1 items-center justify-center px-6">
                  <p data-testid="chat-away-empty" role="status" className="max-w-md text-center text-sm text-chat-foreground-secondary">
                    {labels.awayEmpty}
                  </p>
                </div>
              ) : undefined
            }
            decisionCards={decisionItems}
            decorateMessages={decorate}
            readOnly={readOnly || (current !== null && current.kind !== "owner")}
            fileStaging={fileStaging}
            onOpenFile={onOpenFile}
            onOpenExternal={onOpenExternal}
          />
        </div>
        <SyncedMemoryDrawer client={client} open={memoryOpen} onOpenChange={setMemoryOpen} threadId={null} variant={variant} />
        {mobile ? (
          <MobileSheet open={pickerOpen} onOpenChange={setPickerOpen} title={labels.model} ariaLabel={labels.model} testId="chat-model-sheet" bodyPadding={false}>
            {pickerOpen ? picker : null}
          </MobileSheet>
        ) : null}
      </section>
    </ChatDensityProvider>
  );
}
