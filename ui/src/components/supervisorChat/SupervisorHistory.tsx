// "History": the threads the supervisor's old chat stored. They are read and searched here and never
// written: the conversation now lives in the supervisor's pane sessions, and these are not merged
// into it.
import { ChevronLeft, Search } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { cn } from "../../lib/cn";
import { resolveMailLanguage } from "../../mail/app/i18n/language";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import type { SupervisorThread, SupervisorTurn, ThreadDetail } from "../../lib/supervisorChatTypes";
import { ChatDensityProvider } from "../../remote/chat/ChatDensityContext";
import type { MobileChatMessageProps } from "../../remote/chat/MobileChatMessage";
import { MobileChatWorkspace } from "../../remote/chat/MobileChatWorkspace";
import { Button } from "../ui/button";

const LABELS = {
  en: {
    title: "History", back: "Back to the supervisor", backList: "Back to history", search: "Search history",
    retry: "Try again", loading: "Loading…", searching: "Searching…", noMatch: "Nothing matches.",
    none: "No earlier chats.", list: "Earlier chats", feed: "Earlier chat", noMessages: "No messages in this chat.",
    pick: "Pick an earlier chat to read it.", failed: "Failed", stopped: "Stopped",
    unread: (count: number) => `${count} chats couldn't be read, so they are not fully searched.`,
  },
  ko: {
    title: "이전 대화", back: "수퍼바이저로 돌아가기", backList: "이전 대화 목록으로", search: "이전 대화 검색",
    retry: "다시 시도", loading: "불러오는 중…", searching: "검색 중…", noMatch: "일치하는 대화가 없습니다.",
    none: "이전 대화가 없습니다.", list: "이전 대화 목록", feed: "이전 대화 내용", noMessages: "이 대화에는 메시지가 없습니다.",
    pick: "읽을 대화를 선택하세요.", failed: "실패", stopped: "중지됨",
    unread: (count: number) => `대화 ${count}개를 읽지 못해 전체를 검색하지 못했습니다.`,
  },
} as const;

/** Threads whose messages are read at the same time while searching. */
const SEARCH_READS = 4;

export type SupervisorHistoryProps = {
  /** The chat a link names. */
  readonly threadId?: string | null;
  readonly onThreadChange?: (threadId: string | null) => void;
  readonly client: SupervisorChatClient;
  readonly variant: "desktop" | "mobile";
  readonly onClose: () => void;
  readonly onOpenFile?: (path: string, line?: number) => void;
  readonly onOpenExternal?: (url: string) => void;
};

export function historyMessages(turns: readonly SupervisorTurn[]): MobileChatMessageProps[] {
  const labels = LABELS[resolveMailLanguage()];
  return turns.map((turn) => {
    const at = Date.parse(turn.createdAt);
    const note =
      turn.status === "error" ? (turn.error ?? labels.failed) : turn.status === "cancelled" ? labels.stopped : null;
    return {
      id: turn.turnId,
      role: turn.role,
      content: turn.content,
      timestamp: Number.isFinite(at) ? at : undefined,
      attachments: turn.attachments?.map((attachment, index) => ({
        id: `${turn.turnId}:att:${index}`,
        name: attachment.name,
        type: attachment.mediaType,
        url: attachment.url,
      })),
      footerSlot: note ? <p className="text-xs text-chat-foreground-secondary">{note}</p> : undefined,
      turnTestId: "chat-history-turn",
      turnStatus: turn.status,
    };
  });
}

/** Whether the thread's title, or a message already read from it, holds the query. */
export function threadMatches(thread: SupervisorThread, detail: ThreadDetail | undefined, query: string): boolean {
  const needle = query.trim().toLocaleLowerCase();
  if (!needle) return true;
  return (
    thread.title.toLocaleLowerCase().includes(needle) ||
    Boolean(detail?.turns.some((turn) => turn.content.toLocaleLowerCase().includes(needle)))
  );
}

export function SupervisorHistory({ threadId = null, onThreadChange, client, variant, onClose, onOpenFile, onOpenExternal }: SupervisorHistoryProps) {
  const mobile = variant === "mobile";
  const labels = LABELS[resolveMailLanguage()];
  const [threads, setThreads] = useState<readonly SupervisorThread[] | null>(null);
  const [listError, setListError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [query, setQuery] = useState("");
  const [details, setDetails] = useState<ReadonlyMap<string, ThreadDetail>>(new Map());
  const [unread, setUnread] = useState<ReadonlyMap<string, string>>(new Map());
  const [selectedId, setSelectedId] = useState<string | null>(threadId);
  const select = (id: string | null) => {
    setSelectedId(id);
    onThreadChange?.(id);
  };

  useEffect(() => {
    if (threadId) setSelectedId(threadId);
  }, [threadId]);

  useEffect(() => {
    let live = true;
    setListError(null);
    void client.listThreads().then((result) => {
      if (!live) return;
      if (result.ok) setThreads(result.value.threads);
      else setListError(result.error.message);
    });
    return () => {
      live = false;
    };
  }, [attempt, client]);

  // Searching reads the messages of every thread once; the open thread is read on its own.
  const searching = query.trim().length > 0;
  const wanted = useMemo(() => {
    if (!threads) return [];
    const ids = searching ? threads.map((thread) => thread.threadId) : [];
    if (selectedId) ids.unshift(selectedId);
    return ids.filter((id) => !details.has(id) && !unread.has(id)).slice(0, SEARCH_READS);
  }, [details, searching, selectedId, threads, unread]);
  const wantedKey = wanted.join("\n");

  useEffect(() => {
    if (!wantedKey) return;
    let live = true;
    void Promise.all(
      wantedKey.split("\n").map(async (id) => [id, await client.threadDetail(id)] as const),
    ).then((reads) => {
      if (!live) return;
      setDetails((current) => {
        const next = new Map(current);
        for (const [id, read] of reads) if (read.ok) next.set(id, read.value);
        return next;
      });
      setUnread((current) => {
        const next = new Map(current);
        for (const [id, read] of reads) if (!read.ok) next.set(id, read.error.message);
        return next;
      });
    });
    return () => {
      live = false;
    };
  }, [client, wantedKey]);

  const retry = () => {
    setUnread(new Map());
    setAttempt((value) => value + 1);
  };

  const shown = threads?.filter((thread) => threadMatches(thread, details.get(thread.threadId), query)) ?? [];
  const selected = selectedId ? (threads?.find((thread) => thread.threadId === selectedId) ?? null) : null;
  const detail = selectedId ? details.get(selectedId) : undefined;
  const messages = useMemo(() => historyMessages(detail?.turns ?? []), [detail]);
  const textSm = mobile ? "text-sm" : "text-xs";
  const stillSearching = searching && wanted.length > 0;

  const list = (
    <div
      data-testid="chat-history-list"
      className={cn(
        "flex min-h-0 flex-col gap-2 overflow-y-auto p-3 scrollbar-sleek",
        mobile ? "flex-1" : "w-[264px] shrink-0 border-r border-chat-border",
      )}
    >
      <div className="flex items-center gap-2">
        <Button
          type="button"
          size="sm"
          variant="ghost"
          data-testid="chat-history-close"
          aria-label={labels.back}
          onClick={onClose}
          className={cn("shrink-0 px-1", mobile && "min-h-11 min-w-11")}
        >
          <ChevronLeft aria-hidden className="size-4" />
        </Button>
        <h3 className={cn("font-semibold text-chat-foreground", mobile ? "text-phone-title" : "text-sm")}>{labels.title}</h3>
      </div>
      <label className="flex items-center gap-2 rounded-md border border-chat-border bg-chat-surface px-2.5">
        <Search aria-hidden className="size-3.5 shrink-0 text-chat-foreground-tertiary" />
        <input
          type="search"
          data-testid="chat-history-search"
          aria-label={labels.search}
          placeholder={labels.search}
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          className={cn(
            "min-w-0 flex-1 bg-transparent text-chat-foreground outline-none",
            mobile ? "min-h-11 text-base" : "h-8 text-xs",
          )}
        />
      </label>
      {listError || unread.size > 0 ? (
        <div className="flex flex-col items-start gap-1">
          <p role="alert" data-testid="chat-history-error" className={cn("text-chat-danger", textSm)}>
            {listError ?? labels.unread(unread.size)}
          </p>
          <Button type="button" size="sm" variant="outline" onClick={retry} className={cn(mobile && "min-h-11")}>
            {labels.retry}
          </Button>
        </div>
      ) : null}
      {(threads === null && !listError) || stillSearching ? (
        <p role="status" className={cn("px-2 text-chat-foreground-tertiary", textSm)}>
          {threads === null ? labels.loading : labels.searching}
        </p>
      ) : null}
      {threads !== null && shown.length === 0 && !stillSearching ? (
        <p data-testid="chat-history-empty" className={cn("px-2 text-chat-foreground-secondary", textSm)}>
          {searching ? labels.noMatch : labels.none}
        </p>
      ) : null}
      <ul aria-label={labels.list} className="flex flex-col gap-0.5">
        {shown.map((thread) => (
          <li key={thread.threadId}>
            <button
              type="button"
              data-testid="chat-history-row"
              data-thread-id={thread.threadId}
              aria-current={thread.threadId === selectedId ? "true" : undefined}
              onClick={() => select(thread.threadId)}
              className={cn(
                "flex w-full min-w-0 items-center rounded-md px-2.5 text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                mobile ? "min-h-12 text-phone-body" : "min-h-8 text-[13px]",
                thread.threadId === selectedId
                  ? "bg-chat-surface-raised font-medium text-chat-foreground"
                  : "text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground",
              )}
            >
              <span className="min-w-0 flex-1 truncate">{thread.title}</span>
            </button>
          </li>
        ))}
      </ul>
    </div>
  );

  const transcript = selected ? (
    <MobileChatWorkspace
      readOnlyTranscript
      messages={messages}
      headerTitle={selected.title}
      onBack={mobile ? () => select(null) : undefined}
      backLabel={labels.backList}
      streamTestId="chat-history-feed"
      streamRole="log"
      streamAriaLabel={labels.feed}
      onOpenFile={onOpenFile}
      onOpenExternal={onOpenExternal}
      onSendMessage={() => false}
      emptyState={
        <p role="status" className={cn("py-6 text-center text-chat-foreground-tertiary", textSm)}>
          {detail ? labels.noMessages : (unread.get(selected.threadId) ?? labels.loading)}
        </p>
      }
      className="flex-1"
    />
  ) : mobile ? null : (
    <p className={cn("m-auto text-chat-foreground-tertiary", textSm)}>{labels.pick}</p>
  );

  return (
    <ChatDensityProvider value={variant}>
      <section
        data-testid="supervisor-history"
        aria-label="Supervisor history"
        className="flex h-full min-h-0 min-w-0 flex-1 text-chat-foreground"
      >
        {mobile && selected ? null : list}
        {mobile && !selected ? null : <div className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen">{transcript}</div>}
      </section>
    </ChatDensityProvider>
  );
}
