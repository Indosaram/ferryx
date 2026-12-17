// Lane 10 (plan goat-supervisor-lease-chat-ui rev 4): thread list, turn feed (queued / running
// / completed / error, queued sends drawn from the outbox), harness selector, runtime stamp pills,
// folded children, the synced memory drawer, and a composer that creates a requestId per send
// and reuses it on retry. The props are frozen by task 1; the desktop workspace and the phone
// panel both render this component.
import { ArrowLeft, Brain, List, Plus, Send } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type FormEvent, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import { newRequestId, type SupervisorChatClient } from "../../lib/supervisorChat";
import {
  CHAT_OFFLINE,
  CHAT_OUTBOX_FULL,
  chatEventTouchesThread,
  isDeferredTurn,
  SUPERVISOR_STANDBY,
  TURN_IN_PROGRESS,
  type ChatError,
  type HarnessView,
  type OutboxList,
  type SupervisorThread,
  type ThreadDetail,
} from "../../lib/supervisorChatTypes";
import { StatusGlyph } from "../supervisorPanel/StatusGlyph";
import { Button } from "../ui/button";
import { FoldedChildrenSection } from "./FoldedChildrenSection";
import { RuntimeStampPill } from "./RuntimeStampPill";
import { SyncedMemoryDrawer } from "./SyncedMemoryDrawer";

export type SupervisorChatSurfaceProps = {
  readonly client: SupervisorChatClient;
  readonly variant: "desktop" | "mobile";
  /** Opens this thread (a chat deep link); later changes open the new one. */
  readonly threadId?: string | null;
  readonly onThreadChange?: (threadId: string | null) => void;
  /** New threads bind to this project. */
  readonly projectBinding?: string | null;
  /** Set while the supervisor holder is unreachable: creating a thread is disabled with this reason. */
  readonly holderUnavailableReason?: string | null;
  /** The machine holding queued sends, named beside a queued turn. */
  readonly queueMachineLabel?: string | null;
  /** The workspace is read-only (a stale view): nothing can be sent. */
  readonly readOnly?: boolean;
  /** Decisions waiting on the owner, rendered in the chat flow (desktop only). */
  readonly decisionCards?: ReactNode;
  readonly className?: string;
};

type PendingSend = {
  readonly requestId: string;
  readonly prompt: string;
  readonly threadId: string;
  readonly harnessId: string | null;
};

type DeferredQueuedRow = {
  readonly requestId: string;
  readonly threadId: string;
  readonly prompt: string;
  /** Outbox reads numbered above this started after the daemon queued the send. */
  readonly outboxTicket: number;
};

const QUEUED_COPY = "Queued, will be delivered automatically";

/** What a refused send tells the person, chosen by the refusal's code. */
function sendErrorCopy(error: ChatError): string {
  switch (error.code) {
    case TURN_IN_PROGRESS:
      return "The supervisor is still answering in this thread. Try again when it finishes.";
    case CHAT_OUTBOX_FULL:
      return "Too many messages are waiting to be delivered. Discard one or wait for the supervisor to come back.";
    case SUPERVISOR_STANDBY:
      return error.holderLabel
        ? `The supervisor now runs on ${error.holderLabel}. Try again to send it there.`
        : "The supervisor moved to another computer. Try again to send it there.";
    case CHAT_OFFLINE:
      return "Couldn't reach the supervisor. Try again.";
    default:
      return error.message;
  }
}

export function SupervisorChatSurface({
  client,
  variant,
  threadId,
  onThreadChange,
  projectBinding,
  holderUnavailableReason,
  queueMachineLabel,
  readOnly = false,
  decisionCards,
  className,
}: SupervisorChatSurfaceProps) {
  const mobile = variant === "mobile";
  const initialSelected = threadId ?? null;
  const [selectedId, setSelectedId] = useState<string | null>(initialSelected);
  const selectedRef = useRef<string | null>(initialSelected);
  const lastThreadIdProp = useRef<string | null | undefined>(threadId);
  const [threads, setThreads] = useState<readonly SupervisorThread[]>([]);
  const [threadsLoading, setThreadsLoading] = useState(true);
  const [threadsError, setThreadsError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  const [createError, setCreateError] = useState<string | null>(null);
  const [detail, setDetail] = useState<ThreadDetail | null>(null);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [harnesses, setHarnesses] = useState<readonly HarnessView[]>([]);
  const [harnessError, setHarnessError] = useState<string | null>(null);
  const [harnessId, setHarnessId] = useState<string | null>(null);
  const [outbox, setOutbox] = useState<OutboxList | null>(null);
  const [outboxError, setOutboxError] = useState<string | null>(null);
  const [discardingId, setDiscardingId] = useState<string | null>(null);
  const [draft, setDraft] = useState("");
  const [pending, setPending] = useState<PendingSend | null>(null);
  const [sending, setSending] = useState(false);
  const [sendError, setSendError] = useState<string | null>(null);
  const [deferredQueued, setDeferredQueued] = useState<DeferredQueuedRow | null>(null);
  const [memoryOpen, setMemoryOpen] = useState(false);
  const detailTicket = useRef(0);
  const threadsTicket = useRef(0);
  const outboxTicket = useRef(0);
  const sendingRef = useRef(false);

  const applySelection = useCallback((id: string | null) => {
    selectedRef.current = id;
    setSelectedId(id);
  }, []);

  const selectThread = useCallback(
    (id: string | null) => {
      applySelection(id);
      setPending(null);
      setSendError(null);
      setDeferredQueued((row) => (row && row.threadId === id ? row : null));
      onThreadChange?.(id);
    },
    [applySelection, onThreadChange],
  );

  // A chat deep link: the prop opens a thread, and later changes open the new one.
  useEffect(() => {
    if (threadId === undefined) return;
    const next = threadId ?? null;
    if (next === lastThreadIdProp.current) return;
    lastThreadIdProp.current = next;
    applySelection(next);
    setPending(null);
    setSendError(null);
  }, [applySelection, threadId]);

  const reloadThreads = useCallback(async () => {
    const ticket = ++threadsTicket.current;
    const result = await client.listThreads({ topLevelOnly: true, ...(projectBinding ? { projectBinding } : {}) });
    if (ticket !== threadsTicket.current) return;
    setThreadsLoading(false);
    if (result.ok) {
      setThreads(result.value.threads);
      setThreadsError(null);
    } else {
      setThreadsError(result.error.message);
    }
  }, [client, projectBinding]);

  const reloadDetail = useCallback(
    async (id: string) => {
      const ticket = ++detailTicket.current;
      const result = await client.threadDetail(id);
      if (ticket !== detailTicket.current || selectedRef.current !== id) return;
      if (result.ok) {
        setDetail(result.value);
        setDetailError(null);
      } else {
        setDetailError(result.error.message);
      }
    },
    [client],
  );

  const reloadOutbox = useCallback(async () => {
    const ticket = ++outboxTicket.current;
    const result = await client.outboxList();
    if (ticket !== outboxTicket.current) return;
    if (result.ok) {
      setOutbox(result.value);
      setOutboxError(null);
      // A queued answer means the send was already in the outbox, so a later read without it
      // means it was delivered or discarded: the stand-in row has nothing left to stand in for.
      setDeferredQueued((row) =>
        row && ticket > row.outboxTicket && !result.value.entries.some((entry) => entry.requestId === row.requestId)
          ? null
          : row,
      );
    } else {
      setOutboxError(result.error.message);
    }
  }, [client]);

  useEffect(() => {
    void reloadThreads();
    void reloadOutbox();
    let cancelled = false;
    void (async () => {
      const result = await client.listHarnesses();
      if (cancelled) return;
      if (result.ok) {
        setHarnesses(result.value.harnesses);
        setHarnessError(null);
        setHarnessId(
          (current) =>
            current ??
            (result.value.harnesses.find((h) => h.enabled && h.available)?.id ?? result.value.harnesses[0]?.id ?? null),
        );
      } else {
        setHarnessError(result.error.message);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, reloadThreads, reloadOutbox]);

  useEffect(() => {
    setDetail(null);
    setDetailError(null);
    if (!selectedId) return;
    void reloadDetail(selectedId);
  }, [reloadDetail, selectedId]);

  useEffect(() => {
    if (!selectedId) return;
    return client.watchThread(selectedId, () => {
      void reloadDetail(selectedId);
    });
  }, [client, reloadDetail, selectedId]);

  useEffect(() => {
    return client.subscribe((event) => {
      if (event.kind === "memoryChanged") return;
      if (event.kind === "outboxChanged") {
        void reloadOutbox();
        const current = selectedRef.current;
        if (current) void reloadDetail(current);
        return;
      }
      const current = selectedRef.current;
      if (current && chatEventTouchesThread(event, current)) {
        void reloadDetail(current);
        void reloadThreads();
      }
    });
  }, [client, reloadDetail, reloadOutbox, reloadThreads]);

  const createThread = async () => {
    if (creating || readOnly || holderUnavailableReason) return;
    setCreating(true);
    setCreateError(null);
    const result = await client.createThread({
      ...(projectBinding ? { projectBinding } : {}),
      ...(harnessId ? { harnessId } : {}),
    });
    setCreating(false);
    if (!result.ok) {
      setCreateError(result.error.message);
      return;
    }
    const thread = result.value;
    setThreads((current) => [thread, ...current.filter((t) => t.threadId !== thread.threadId)]);
    selectThread(thread.threadId);
  };

  const runSend = async (send: PendingSend) => {
    if (sendingRef.current || readOnly) return;
    sendingRef.current = true;
    setPending(send);
    setSending(true);
    setSendError(null);
    const result = await client.sendTurn(send.threadId, {
      prompt: send.prompt,
      requestId: send.requestId,
      ...(send.harnessId ? { harnessId: send.harnessId } : {}),
    });
    sendingRef.current = false;
    setSending(false);
    if (!result.ok) {
      // The send stays pending: a retry reuses its requestId so the holder runs it at most once.
      setSendError(sendErrorCopy(result.error));
      return;
    }
    const answer = result.value;
    setDeferredQueued(null);
    const settled = !isDeferredTurn(answer);
    if (settled && answer.status === "error") {
      setSendError(answer.error ?? "The supervisor turn failed.");
    }
    // A queued or running send is no longer pending: it lives in the outbox or the thread feed.
    // A settled send (completed, or a turn that errored) spent its key and is never retried.
    setPending(null);
    setDraft((current) => (current.trim() === send.prompt ? "" : current));
    if (!settled && answer.status === "queued") {
      setDeferredQueued({
        requestId: answer.requestId,
        threadId: send.threadId,
        prompt: send.prompt,
        outboxTicket: outboxTicket.current,
      });
    }
    if (selectedRef.current === send.threadId) void reloadDetail(send.threadId);
    void reloadThreads();
    void reloadOutbox();
  };

  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!selectedId || sending || readOnly) return;
    const prompt = draft.trim();
    if (!prompt) return;
    // Re-sending the refused prompt is a retry of the same send, not a new one.
    const send: PendingSend =
      pending !== null && pending.threadId === selectedId && pending.prompt === prompt
        ? pending
        : { requestId: newRequestId(), prompt, threadId: selectedId, harnessId };
    void runSend(send);
  };

  const discardOutbox = async (requestId: string) => {
    if (discardingId) return;
    setDiscardingId(requestId);
    setOutboxError(null);
    const result = await client.outboxDiscard(requestId);
    setDiscardingId(null);
    if (!result.ok) {
      setOutboxError(result.error.message);
      return;
    }
    setOutbox((current) =>
      current ? { ...current, entries: current.entries.filter((entry) => entry.requestId !== requestId) } : current,
    );
    setDeferredQueued((row) => (row && row.requestId === requestId ? null : row));
    await reloadOutbox();
  };

  const showList = !mobile || selectedId === null;
  const showMain = !mobile || selectedId !== null;
  // Desktop: threads live in a popover from the top bar; mobile keeps the list panel.
  const [threadsOpen, setThreadsOpen] = useState(false);
  const threadsPopRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!threadsOpen) return;
    const onDown = (event: MouseEvent) => {
      if (!threadsPopRef.current?.contains(event.target as Node)) setThreadsOpen(false);
    };
    const onKey = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") setThreadsOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [threadsOpen]);
  const selectedThreadInList = selectedId ? (threads.find((t) => t.threadId === selectedId) ?? null) : null;
  const title = detail?.thread.title ?? selectedThreadInList?.title ?? "Supervisor chat";
  const threadOutbox = selectedId && outbox ? outbox.entries.filter((entry) => entry.threadId === selectedId) : [];
  const queuedEntries = threadOutbox.filter((entry) => entry.state === "queued");
  const failedEntries = threadOutbox.filter((entry) => entry.state === "failed");
  const localQueued =
    deferredQueued &&
    deferredQueued.threadId === selectedId &&
    !(outbox?.entries ?? []).some((entry) => entry.requestId === deferredQueued.requestId)
      ? deferredQueued
      : null;
  const queueLabel = queueMachineLabel ?? outbox?.machineId ?? null;
  const newThreadDisabled = creating || readOnly || Boolean(holderUnavailableReason);
  const parentThreadId = detail?.thread.parentThreadId ?? null;

  // The thread list markup, reused by the desktop popover and the mobile list panel.
  const threadListContent = (
    <>
      <div className="flex items-center justify-between gap-2">
        <h3 className={cn("font-semibold text-chat-foreground", mobile ? "text-phone-title" : "text-[13px]")}>Threads</h3>
        <div className="flex items-center gap-1.5">
          {!showMain ? (
            <Button
              type="button"
              size="sm"
              variant="outline"
              data-testid="chat-memory-button"
              aria-label="Synced memory"
              aria-expanded={memoryOpen}
              onClick={() => setMemoryOpen((value) => !value)}
              className={cn(
                "border-chat-border bg-chat-surface-raised text-chat-foreground hover:bg-chat-row-hover",
                mobile && "min-h-11 text-phone-body",
              )}
            >
              <Brain aria-hidden className="size-4" />
              <span className="sr-only">Memory</span>
            </Button>
          ) : null}
          <Button
            type="button"
            size="sm"
            data-testid="chat-new-thread"
            disabled={newThreadDisabled}
            onClick={() => void createThread()}
            className={cn(
              "bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90",
              mobile && "min-h-11 text-phone-body",
            )}
          >
            <Plus aria-hidden className="size-4" />
            {creating ? "Creating…" : "New thread"}
          </Button>
        </div>
      </div>
      {holderUnavailableReason ? (
        <p role="status" data-testid="chat-new-thread-reason" className={cn("text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>
          {holderUnavailableReason}
        </p>
      ) : null}
      {readOnly ? (
        <p role="status" data-testid="chat-readonly" className={cn("text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>
          Read-only view: sending is disabled.
        </p>
      ) : null}
      {createError ? (
        <p role="alert" data-testid="chat-create-error" className={cn("text-chat-danger", mobile ? "text-sm" : "text-xs")}>
          {createError}
        </p>
      ) : null}
      {threadsError ? (
        <div className="flex flex-col gap-1">
          <p role="alert" data-testid="chat-threads-error" className={cn("text-chat-danger", mobile ? "text-sm" : "text-xs")}>
            {threadsError}
          </p>
          <Button
            type="button"
            size="sm"
            variant="outline"
            data-testid="chat-threads-retry"
            onClick={() => void reloadThreads()}
            className={cn("self-start border-chat-border bg-chat-surface-raised text-chat-foreground hover:bg-chat-row-hover", mobile && "min-h-11 text-phone-body")}
          >
            Try again
          </Button>
        </div>
      ) : null}
      {threadsLoading && threads.length === 0 && !threadsError ? (
        <p role="status" className={cn("text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>
          Loading threads…
        </p>
      ) : null}
      {!threadsLoading && threads.length === 0 && !threadsError ? (
        <p data-testid="chat-threads-empty" className={cn("text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>
          No threads yet. Create one to start the conversation.
        </p>
      ) : null}
      {threads.length > 0 ? (
        <ul data-testid="chat-thread-list" className="flex min-h-0 flex-col gap-0.5 overflow-y-auto">
          {threads.map((thread) => {
            const selected = selectedId === thread.threadId;
            return (
              <li key={thread.threadId}>
                <button
                  type="button"
                  data-testid="chat-thread-row"
                  data-thread-id={thread.threadId}
                  aria-current={selected ? "true" : undefined}
                  onClick={() => {
                    selectThread(thread.threadId);
                    setThreadsOpen(false);
                  }}
                  className={cn(
                    "flex w-full min-w-0 items-center gap-2 rounded-lg px-2 text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                    mobile ? "min-h-11 text-phone-body" : "min-h-8 text-[13px]",
                    selected ? "bg-chat-surface-raised text-chat-foreground" : "text-chat-foreground-secondary hover:bg-chat-row-hover",
                  )}
                >
                  <span className="min-w-0 flex-1 truncate">{thread.title}</span>
                  {thread.childCount > 0 ? (
                    <span className={cn("shrink-0 tabular-nums text-chat-foreground-tertiary", mobile ? "text-xs" : "text-[11px]")}>
                      {thread.childCount}
                    </span>
                  ) : null}
                </button>
              </li>
            );
          })}
        </ul>
      ) : null}
    </>
  );

  const memoryDrawer = (
    <SyncedMemoryDrawer
      client={client}
      open={memoryOpen}
      onOpenChange={setMemoryOpen}
      projectBinding={projectBinding}
      threadId={selectedId}
      variant={variant}
    />
  );

  return (
    <section
      data-testid="supervisor-chat-surface"
      data-variant={variant}
      aria-label="Supervisor chat"
      className={cn(
        "flex h-full min-h-0 text-chat-foreground",
        mobile ? "flex-col gap-3 text-phone-body" : "flex-col text-[13px]",
        className,
      )}
    >
      {mobile && showList ? (
        <div
          data-testid="chat-thread-list-panel"
          className={cn("flex min-w-0 flex-1 flex-col gap-2")}
        >
          {threadListContent}
        </div>
      ) : null}

      {showMain ? (
        <div data-testid="chat-main-panel" className="flex min-h-0 min-w-0 flex-1 flex-col">
          <div className="flex shrink-0 items-center gap-2 border-b border-chat-border px-4 py-2.5">
            {mobile && selectedId ? (
              <button
                type="button"
                data-testid="chat-back-to-threads"
                aria-label="Back to threads"
                onClick={() => selectThread(null)}
                className="flex size-11 shrink-0 items-center justify-center rounded-lg text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <ArrowLeft aria-hidden className="size-5" />
              </button>
            ) : null}
            {!mobile ? (
              <div className="relative shrink-0" ref={threadsPopRef}>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  data-testid="chat-threads-toggle"
                  aria-label="Threads"
                  aria-expanded={threadsOpen}
                  onClick={() => setThreadsOpen((value) => !value)}
                  className="border-chat-border bg-chat-surface-raised text-chat-foreground hover:bg-chat-row-hover"
                >
                  <List aria-hidden className="size-4" />
                </Button>
                {threadsOpen ? (
                  <div
                    data-testid="chat-threads-popover"
                    role="dialog"
                    aria-label="Threads"
                    className="absolute left-0 top-full z-20 mt-1 flex max-h-[60vh] w-64 flex-col gap-2 overflow-y-auto rounded-lg border border-chat-border bg-chat-surface p-3 shadow-lg"
                  >
                    {threadListContent}
                  </div>
                ) : null}
              </div>
            ) : null}
            <h3 className={cn("min-w-0 flex-1 truncate font-semibold text-chat-foreground", mobile ? "text-phone-title" : "text-[13px]")}>{title}</h3>
            {parentThreadId ? (
              <button
                type="button"
                data-testid="chat-open-parent"
                onClick={() => selectThread(parentThreadId)}
                className={cn(
                  "shrink-0 rounded-md border border-chat-border px-2 text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  mobile ? "min-h-11 text-phone-label" : "min-h-7 text-xs",
                )}
              >
                Parent thread
              </button>
            ) : null}
            <Button
              type="button"
              size="sm"
              variant="outline"
              data-testid="chat-memory-button"
              aria-label="Synced memory"
              aria-expanded={memoryOpen}
              onClick={() => setMemoryOpen((value) => !value)}
              className={cn(
                "shrink-0 border-chat-border bg-chat-surface-raised text-chat-foreground hover:bg-chat-row-hover",
                mobile && "min-h-11 text-phone-body",
              )}
            >
              <Brain aria-hidden className="size-4" />
              <span className={mobile ? "sr-only" : ""}>Memory</span>
            </Button>
          </div>

          {mobile ? null : memoryDrawer}

          {detailError ? (
            <p role="alert" data-testid="chat-detail-error" className={cn("shrink-0 px-4 text-chat-danger", mobile ? "text-sm" : "text-xs")}>
              {detailError}
            </p>
          ) : null}

          {selectedId === null ? (
            <p data-testid="chat-no-thread" className={cn("flex-1 px-4 pt-6 text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>
              Select a thread or create one to send a message.
            </p>
          ) : detail === null && !detailError ? (
            <p role="status" className={cn("flex-1 px-4 pt-6 text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>
              Loading conversation…
            </p>
          ) : null}

          {selectedId !== null && detail ? (
            <div className="min-h-0 flex-1 overflow-y-auto">
              <div className={cn("mx-auto flex max-w-[760px] flex-col gap-3 px-4 py-4", mobile && "px-3")}>
                {detail.turns.length > 0 ? (
                  <ol role="log" aria-label="Turn feed" data-testid="chat-turns" className="flex flex-col gap-3">
                    {detail.turns.map((turn) => {
                      const user = turn.role === "user";
                      return (
                        <li
                          key={turn.turnId}
                          data-testid="chat-turn"
                          data-role={turn.role}
                          data-status={turn.status}
                          className={cn(
                            "flex max-w-full flex-col gap-1 break-words",
                            user
                              ? cn("self-end rounded-xl bg-chat-user-bubble px-3 py-2", mobile ? "max-w-[85%] rounded-[20px]" : "max-w-[85%]")
                              : "self-start border-l-2 border-chat-border pl-3",
                          )}
                        >
                          <div className={cn("flex items-center gap-1.5 text-chat-foreground-secondary", mobile ? "text-xs" : "text-[11px]")}>
                            <span className="font-medium">{user ? "You" : "Supervisor"}</span>
                            {turn.status === "running" ? (
                              <>
                                <StatusGlyph state="working" className="size-3.5" />
                                <span role="status" data-testid="chat-turn-status">Running…</span>
                              </>
                            ) : null}
                            {turn.status === "error" ? (
                              <>
                                <StatusGlyph state="failed" className="size-3.5" />
                                <span data-testid="chat-turn-status" className="text-chat-danger">Failed</span>
                              </>
                            ) : null}
                          </div>
                          <p className={cn("whitespace-pre-wrap text-chat-foreground", mobile ? "text-sm" : "text-[13px]")}>{turn.content}</p>
                          {turn.status === "error" && turn.error ? (
                            <p role="alert" className={cn("text-chat-danger", mobile ? "text-sm" : "text-xs")}>
                              {turn.error}
                            </p>
                          ) : null}
                          {!user && turn.stamp ? (
                            <RuntimeStampPill stamp={turn.stamp} durationMs={turn.durationMs} compact={mobile} />
                          ) : null}
                        </li>
                      );
                    })}
                  </ol>
                ) : queuedEntries.length === 0 && failedEntries.length === 0 && localQueued === null ? (
                  <p data-testid="chat-turns-empty" className={cn("text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>
                    No messages yet. Send the first one.
                  </p>
                ) : null}

                {decisionCards ? <div data-testid="chat-decisions" className="flex flex-col gap-3">{decisionCards}</div> : null}
              </div>
            </div>
          ) : null}

          {selectedId !== null && detail && detail.children.length > 0 ? (
            <div className="shrink-0 px-4 pb-2">
              <FoldedChildrenSection items={detail.children} onOpenChild={selectThread} variant={variant} />
            </div>
          ) : null}

          {selectedId !== null && (localQueued || queuedEntries.length > 0 || failedEntries.length > 0 || outboxError) ? (
            <div data-testid="chat-outbox" className="flex shrink-0 flex-col gap-1.5">
              {localQueued ? (
                <div
                  data-testid="chat-queued-turn"
                  data-request-id={localQueued.requestId}
                  className={cn(
                    "flex flex-col gap-1 rounded-lg border border-chat-border bg-chat-surface px-3 py-2",
                    mobile && "rounded-xl",
                  )}
                >
                  <p className={cn("whitespace-pre-wrap break-words text-chat-foreground", mobile ? "text-sm" : "text-[13px]")}>{localQueued.prompt}</p>
                  <div className={cn("flex items-center gap-1.5 text-chat-foreground-secondary", mobile ? "text-xs" : "text-[11px]")}>
                    <StatusGlyph state="idle" className="size-3.5" />
                    <span role="status">{QUEUED_COPY}</span>
                    {queueLabel ? <span>· {queueLabel}</span> : null}
                  </div>
                </div>
              ) : null}
              {queuedEntries.map((entry) => (
                <div
                  key={entry.requestId}
                  data-testid="chat-queued-turn"
                  data-request-id={entry.requestId}
                  className={cn(
                    "flex flex-col gap-1 rounded-lg border border-chat-border bg-chat-surface px-3 py-2",
                    mobile && "rounded-xl",
                  )}
                >
                  <p className={cn("whitespace-pre-wrap break-words text-chat-foreground", mobile ? "text-sm" : "text-[13px]")}>{entry.prompt}</p>
                  <div className={cn("flex items-center gap-1.5 text-chat-foreground-secondary", mobile ? "text-xs" : "text-[11px]")}>
                    <StatusGlyph state="idle" className="size-3.5" />
                    <span role="status">{QUEUED_COPY}</span>
                    {queueLabel ? <span>· {queueLabel}</span> : null}
                  </div>
                </div>
              ))}
              {failedEntries.map((entry) => (
                <div
                  key={entry.requestId}
                  data-testid="chat-outbox-failed"
                  data-request-id={entry.requestId}
                  className={cn(
                    "flex flex-col gap-1 rounded-lg border border-chat-border bg-chat-surface px-3 py-2",
                    mobile && "rounded-xl",
                  )}
                >
                  <p className={cn("whitespace-pre-wrap break-words text-chat-foreground", mobile ? "text-sm" : "text-[13px]")}>{entry.prompt}</p>
                  <div className="flex flex-wrap items-center gap-2">
                    <StatusGlyph state="failed" className="size-3.5" />
                    <p role="alert" data-testid="chat-outbox-error" className={cn("min-w-0 flex-1 text-chat-danger", mobile ? "text-sm" : "text-xs")}>
                      {entry.lastError ?? "The queued send failed."}
                    </p>
                    <button
                      type="button"
                      data-testid="chat-outbox-discard"
                      disabled={discardingId === entry.requestId}
                      onClick={() => void discardOutbox(entry.requestId)}
                      className={cn(
                        "shrink-0 rounded-md border border-chat-border px-2 text-chat-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
                        mobile ? "min-h-11 text-phone-label" : "min-h-7 text-xs",
                      )}
                    >
                      Discard
                    </button>
                  </div>
                </div>
              ))}
              {outboxError ? (
                <p role="alert" data-testid="chat-outbox-list-error" className={cn("text-chat-danger", mobile ? "text-sm" : "text-xs")}>
                  {outboxError}
                </p>
              ) : null}
            </div>
          ) : null}

          <form onSubmit={onSubmit} className="flex shrink-0 flex-col gap-2 border-t border-chat-border px-4 py-3">
            <div className={cn("mx-auto flex w-full max-w-[760px] flex-col gap-2", mobile && "max-w-full")}>
              <div className="flex flex-wrap items-center gap-2">
                <label className="flex items-center gap-1.5">
                  <span className={cn("text-chat-foreground-secondary", mobile ? "text-phone-label" : "text-xs")}>Harness</span>
                  <select
                    data-testid="chat-harness-select"
                    aria-label="Harness"
                    value={harnessId ?? ""}
                    onChange={(event) => setHarnessId(event.target.value || null)}
                    className={cn(
                      "rounded-lg border border-chat-composer-border bg-chat-surface px-2 text-chat-foreground focus:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                      mobile ? "min-h-11 text-base" : "min-h-8 text-xs",
                    )}
                  >
                    <option value="">Default harness</option>
                    {harnesses.map((harness) => (
                      <option key={harness.id} value={harness.id} disabled={!harness.enabled || !harness.available}>
                        {harness.name}
                        {!harness.enabled || !harness.available ? " (unavailable)" : ""}
                      </option>
                    ))}
                  </select>
                </label>
                {harnessError ? (
                  <span role="alert" data-testid="chat-harness-error" className={cn("text-chat-danger", mobile ? "text-sm" : "text-xs")}>
                    {harnessError}
                  </span>
                ) : null}
              </div>
              <label className="flex flex-col gap-1">
                <span className="sr-only">Message the supervisor</span>
                <textarea
                  data-testid="chat-composer-input"
                  aria-label="Message the supervisor"
                  placeholder={selectedId ? "Ask the supervisor…" : "Select or create a thread to send a message"}
                  value={draft}
                  rows={2}
                  disabled={readOnly || sending}
                  onChange={(event) => setDraft(event.target.value)}
                  className={cn(
                    "w-full resize-none rounded-lg border border-chat-composer-border bg-chat-surface px-2.5 py-1.5 text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-60",
                    mobile ? "min-h-11 text-base" : "text-[13px]",
                  )}
                />
              </label>
              {sendError ? (
                <div className="flex flex-wrap items-center gap-2">
                  <p role="alert" data-testid="chat-send-error" className={cn("min-w-0 flex-1 text-chat-danger", mobile ? "text-sm" : "text-xs")}>
                    {sendError}
                  </p>
                  {pending && !sending && !readOnly ? (
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      data-testid="chat-retry"
                      onClick={() => void runSend(pending)}
                      className={cn("shrink-0 border-chat-border bg-chat-surface-raised text-chat-foreground hover:bg-chat-row-hover", mobile && "min-h-11 text-phone-body")}
                    >
                      Retry
                    </Button>
                  ) : null}
                </div>
              ) : null}
              <div className="flex items-center justify-end">
                <Button
                  type="submit"
                  size="sm"
                  data-testid="chat-send"
                  disabled={!draft.trim() || sending || readOnly || !selectedId}
                  className={cn("bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90", mobile && "min-h-11 text-phone-body")}
                >
                  <Send aria-hidden className="size-4" />
                  {sending ? "Sending…" : "Send"}
                </Button>
              </div>
            </div>
          </form>
        </div>
      ) : null}
      {/* The phone's sheet opens from the thread list as well as from a thread. */}
      {mobile ? memoryDrawer : null}
    </section>
  );
}
