// Lane 10 (plan goat-supervisor-lease-chat-ui rev 4): search, scope filter, user-edited badge,
// the remember form (a secret-blocked refusal shows its error and keeps the draft), forget, and
// a refresh on every `memoryChanged` event, and how agent memory syncs (it comes with the list).
// The props are frozen by task 1.
import { Check, ChevronDown, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";

import { cn } from "../../lib/cn";
import { MobileSheet } from "../../remote/chat/MobileSheet";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import { isSupervisorConnectionFailure, useReconnectRetry } from "../../lib/supervisorConnection";
import type { MemoryScope, MemorySync, SyncedMemory } from "../../lib/supervisorChatTypes";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { SupervisorReconnecting } from "../supervisorPanel/SupervisorReconnecting";
import { ErrorNote } from "../ui/ErrorNote";
import { MemorySyncStatus } from "./MemorySyncStatus";

import { tr } from "../../mail/app/i18n/language";
export type SyncedMemoryDrawerProps = {
  readonly client: SupervisorChatClient;
  /** The other computer whose memory this is; absent for this one. */
  readonly computer?: string;
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
  /** Scopes the list and the remember form to a project. */
  readonly projectBinding?: string | null;
  /** Offers `thread` scope for this thread. */
  readonly threadId?: string | null;
  readonly variant: "desktop" | "mobile";
  /** Render inline inside a parent drawer/tab without a dialog or MobileSheet wrapper. */
  readonly embedded?: boolean;
};

const SCOPE_LABEL: Record<MemoryScope, string> = {
  get all_projects() { return tr("All projects", "모든 프로젝트"); },
  get project() { return tr("This project", "이 프로젝트"); },
  get thread() { return tr("This thread", "이 대화"); },
};

/** The scopes the filter and the remember form may offer for this drawer. */
export function availableMemoryScopes(threadId: string | null | undefined, projectBinding: string | null | undefined): MemoryScope[] {
  const scopes: MemoryScope[] = ["all_projects"];
  if (projectBinding) scopes.push("project");
  if (threadId) scopes.push("thread");
  return scopes;
}

/** The scope a stored memory belongs to, by its own binding fields. */
function memoryScopeName(memory: SyncedMemory): string {
  if (memory.scope === "thread" && memory.threadId) return SCOPE_LABEL.thread;
  if (memory.scope === "project") return memory.projectBinding ?? SCOPE_LABEL.project;
  return SCOPE_LABEL[memory.scope];
}

type LoadState =
  | { readonly kind: "loading" }
  | { readonly kind: "ready"; readonly memories: readonly SyncedMemory[] }
  | { readonly kind: "error"; readonly error: PlainError };

export function SyncedMemoryDrawer({ client, open, onOpenChange, projectBinding, threadId, variant, computer, embedded = false }: SyncedMemoryDrawerProps) {
  const mobile = variant === "mobile";
  const scopes = availableMemoryScopes(threadId, projectBinding);
  const [search, setSearch] = useState("");
  const [filterScope, setFilterScope] = useState<MemoryScope>("all_projects");
  const [load, setLoad] = useState<LoadState>({ kind: "loading" });
  const [sync, setSync] = useState<MemorySync | null>(null);
  const [answeredOn, setAnsweredOn] = useState<string | undefined>(undefined);
  const [draft, setDraft] = useState("");
  const [draftScope, setDraftScope] = useState<MemoryScope>("all_projects");
  const [scopeMenuOpen, setScopeMenuOpen] = useState(false);
  const [remembering, setRemembering] = useState(false);
  // A read or a write that could not reach the supervisor; the read is made again on a timer.
  const [lost, setLost] = useState(false);
  const [rememberError, setRememberError] = useState<PlainError | null>(null);
  const [forgetError, setForgetError] = useState<PlainError | null>(null);
  const [forgettingId, setForgettingId] = useState<string | null>(null);
  const requestRef = useRef(0);
  const scopeMenuRef = useRef<HTMLDivElement | null>(null);

  const refresh = useCallback(async () => {
    const ticket = ++requestRef.current;
    const query = {
      ...(filterScope !== "all_projects" ? { scope: filterScope } : {}),
      ...(search.trim() ? { q: search.trim() } : {}),
      ...(filterScope === "project" && projectBinding ? { projectBinding } : {}),
      ...(filterScope === "thread" && threadId ? { threadId } : {}),
    };
    const result = await client.queryMemories(Object.keys(query).length > 0 ? query : undefined);
    if (ticket !== requestRef.current) return;
    setLost(!result.ok && isSupervisorConnectionFailure(result.error));
    if (result.ok) {
      setLoad({ kind: "ready", memories: result.value.memories });
      setSync(result.value.sync ?? null);
      setAnsweredOn(result.value.answeredOn);
    } else if (!isSupervisorConnectionFailure(result.error)) {
      setLoad({ kind: "error", error: plainError(result.error, tr("Couldn't load memories.", "메모리를 불러오지 못했습니다.")) });
    }
  }, [client, filterScope, projectBinding, search, threadId]);

  // A new open (or a reopened drawer) starts clean and reads fresh state.
  useEffect(() => {
    if (!open) {
      setScopeMenuOpen(false);
      return;
    }
    setSearch("");
    setFilterScope("all_projects");
    setDraft("");
    setScopeMenuOpen(false);
    setRememberError(null);
    setForgetError(null);
    setDraftScope(projectBinding ? "project" : "all_projects");
  }, [open, projectBinding, threadId]);

  useEffect(() => {
    if (!scopeMenuOpen) return;
    const onPointerDown = (event: PointerEvent) => {
      if (scopeMenuRef.current && !scopeMenuRef.current.contains(event.target as Node)) {
        setScopeMenuOpen(false);
      }
    };
    document.addEventListener("pointerdown", onPointerDown);
    return () => document.removeEventListener("pointerdown", onPointerDown);
  }, [scopeMenuOpen]);

  useEffect(() => {
    if (!open) return;
    void refresh();
  }, [open, refresh]);
  useReconnectRetry(open && lost, refresh);

  useEffect(() => {
    if (!open) return;
    return client.subscribe((event) => {
      if (event.kind === "memoryChanged") void refresh();
    });
  }, [client, open, refresh]);

  // Escape closes the desktop drawer (the mobile sheet or parent side panel owns its own Escape handling).
  useEffect(() => {
    if (!open || mobile || embedded) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (scopeMenuOpen) {
        setScopeMenuOpen(false);
        return;
      }
      onOpenChange(false);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [embedded, mobile, onOpenChange, open, scopeMenuOpen]);

  const onRemember = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const content = draft.trim();
    if (!content || remembering) return;
    setRemembering(true);
    setRememberError(null);
    const result = await client.putMemory({
      scope: draftScope,
      content,
      editedByUser: true,
      ...(draftScope === "project" && projectBinding ? { projectBinding } : {}),
      ...(draftScope === "thread" && threadId ? { threadId } : {}),
    });
    setRemembering(false);
    if (result.ok) {
      setDraft("");
      await refresh();
      return;
    }
    // A refusal keeps the draft and shows a plain error with details behind "Details".
    if (isSupervisorConnectionFailure(result.error)) setLost(true);
    else setRememberError(plainError(result.error, tr("Couldn't save that memory.", "메모리를 저장하지 못했습니다.")));
  };

  const onForget = async (memoryId: string) => {
    if (forgettingId) return;
    setForgettingId(memoryId);
    setForgetError(null);
    const result = await client.forgetMemory(memoryId);
    setForgettingId(null);
    if (result.ok) {
      await refresh();
      return;
    }
    if (isSupervisorConnectionFailure(result.error)) setLost(true);
    else setForgetError(plainError(result.error, tr("Couldn't forget that memory.", "메모리를 삭제하지 못했습니다.")));
  };

  if (!open) return null;

  const body = (
    <div data-testid="synced-memory-drawer" data-variant={variant} className={cn("flex min-h-0 flex-1 flex-col gap-3", mobile && !embedded && "px-2 pb-3")}>
      <div className="flex flex-col gap-2">
        <label className="flex flex-col gap-1">
          <span className={cn("text-chat-foreground-secondary", mobile ? "text-phone-label" : "text-xs")}>{tr("Search memories", "메모리 검색")}</span>
          <input
            type="search"
            data-testid="memory-search"
            aria-label={tr("Search memories", "메모리 검색")}
            placeholder={tr("Search memories", "메모리 검색")}
            value={search}
            onChange={(event) => setSearch(event.target.value)}
            className={cn(
              "w-full rounded-lg border border-chat-composer-border bg-chat-surface px-2.5 text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              mobile ? "min-h-11 text-base" : "min-h-8 text-[13px]",
            )}
          />
        </label>
        {scopes.length > 1 ? <div role="group" aria-label={tr("Filter by scope", "범위별 보기")} className="flex flex-wrap gap-1">
          {scopes.map((scope) => (
            <button
              key={scope}
              type="button"
              data-testid={`memory-scope-${scope}`}
              aria-pressed={filterScope === scope}
              onClick={() => setFilterScope(scope)}
              className={cn(
                "rounded-md border px-2 transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                mobile ? "min-h-11 text-phone-label" : "min-h-7 text-xs",
                filterScope === scope
                  ? "border-chat-primary bg-chat-primary text-chat-primary-foreground"
                  : "border-chat-border bg-chat-surface-raised text-chat-foreground hover:bg-chat-row-hover",
              )}
            >
              {SCOPE_LABEL[scope]}
            </button>
          ))}
        </div> : null}
      </div>

      {sync ? <MemorySyncStatus sync={sync} mobile={mobile} computer={answeredOn ?? computer ?? client.computer} /> : null}

      <div className="min-h-0 flex-1 overflow-y-auto">
        {lost ? <SupervisorReconnecting className="py-2" /> : null}
        {load.kind === "loading" ? lost ? null : (
          <p role="status" className={cn("py-2 text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>
            {tr("Loading memories…", "메모리 불러오는 중…")}
          </p>
        ) : load.kind === "error" ? (
          <ErrorNote error={load.error} data-testid="memory-load-error" className={cn("py-2", mobile ? "text-sm" : "text-xs")} />
        ) : sync?.status.storeError ? null : load.memories.length === 0 ? (
          <p data-testid="memory-empty" className={cn("py-2 text-chat-foreground-secondary", mobile ? "text-sm" : "text-xs")}>
            {search.trim() ? tr("No memories match this search.", "검색 결과가 없습니다.") : tr("No memories remembered yet.", "아직 저장된 메모리가 없습니다.")}
          </p>
        ) : (
          <ul className="flex flex-col gap-1.5">
            {load.memories.map((memory) => (
              <li
                key={memory.memoryId}
                data-testid="memory-row"
                data-memory-id={memory.memoryId}
                data-scope={memory.scope}
                className={cn(
                  "flex flex-col gap-1 rounded-lg border border-chat-border bg-chat-surface-raised",
                  mobile ? "px-3 py-2.5" : "px-2.5 py-2",
                )}
              >
                <p className={cn("whitespace-pre-wrap break-words text-chat-foreground", mobile ? "text-sm" : "text-[13px]")}>{memory.content}</p>
                <div className={cn("flex flex-wrap items-center gap-2 text-chat-foreground-tertiary", mobile ? "text-xs" : "text-[11px]")}>
                  <span className="truncate">{memoryScopeName(memory)}</span>
                  {memory.editedByUser ? (
                    <span data-testid="memory-edited-badge" className="rounded-md border border-chat-border px-1.5 text-chat-foreground-secondary">
                      {tr("Edited by you", "내가 수정함")}
                    </span>
                  ) : null}
                  <button
                    type="button"
                    data-testid="memory-forget"
                    disabled={forgettingId === memory.memoryId}
                    onClick={() => void onForget(memory.memoryId)}
                    className={cn(
                      "ml-auto rounded-md border border-chat-border px-2 text-chat-danger transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
                      mobile ? "min-h-11 text-phone-label" : "min-h-7 text-xs",
                    )}
                  >
                    {tr("Forget", "잊기")}
                  </button>
                </div>
              </li>
            ))}
          </ul>
        )}
        <ErrorNote error={forgetError} data-testid="memory-forget-error" className={cn("pt-1", mobile ? "text-sm" : "text-xs")} />
      </div>

      <form onSubmit={(event) => void onRemember(event)} className="flex shrink-0 flex-col gap-2 border-t border-chat-border pt-2">
        <label className="flex flex-col gap-1">
          <span className={cn("text-chat-foreground-secondary", mobile ? "text-phone-label" : "text-xs")}>{tr("Remember something", "기억할 내용 추가")}</span>
          <textarea
            data-testid="memory-remember-input"
            aria-label={tr("Remember something", "기억할 내용 추가")}
            placeholder={tr("What should the supervisor remember?", "수퍼바이저가 무엇을 기억할까요?")}
            value={draft}
            rows={2}
            onChange={(event) => setDraft(event.target.value)}
            className={cn(
              "w-full resize-none rounded-lg border border-chat-composer-border bg-chat-surface px-2.5 py-1.5 text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              mobile ? "min-h-11 text-base" : "text-[13px]",
            )}
          />
        </label>
        <div className="flex items-center gap-2">
          <div
            ref={scopeMenuRef}
            className="relative"
            onKeyDown={(event) => {
              if (event.key === "Escape" && scopeMenuOpen) {
                event.preventDefault();
                event.stopPropagation();
                setScopeMenuOpen(false);
              }
            }}
          >
            <button
              type="button"
              data-testid="memory-remember-scope"
              data-value={draftScope}
              aria-label={tr(`Memory scope: ${SCOPE_LABEL[draftScope]}`, `메모리 범위: ${SCOPE_LABEL[draftScope]}`)}
              aria-haspopup="listbox"
              aria-expanded={scopeMenuOpen}
              disabled={scopes.length <= 1}
              onClick={() => setScopeMenuOpen((prev) => !prev)}
              className={cn(
                "inline-flex items-center gap-1.5 rounded-lg border border-chat-composer-border bg-chat-surface px-2.5 text-chat-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-70",
                mobile ? "min-h-11 text-phone-label" : "min-h-8 text-xs",
              )}
            >
              <span>{SCOPE_LABEL[draftScope]}</span>
              {scopes.length > 1 ? <ChevronDown aria-hidden className="size-3.5 text-chat-foreground-tertiary" /> : null}
            </button>
            {scopeMenuOpen && scopes.length > 1 ? (
              <div
                role="listbox"
                aria-label={tr("Memory scope", "메모리 범위")}
                data-testid="memory-remember-scope-menu"
                data-native-terminal-yield="off"
                className="absolute bottom-full left-0 z-30 mb-1 flex min-w-[10rem] flex-col gap-0.5 rounded-lg border border-chat-border bg-chat-surface p-1 shadow-lg"
              >
                {scopes.map((scope) => {
                  const selected = scope === draftScope;
                  return (
                    <button
                      key={scope}
                      type="button"
                      role="option"
                      aria-selected={selected}
                      data-testid={`memory-remember-scope-option-${scope}`}
                      onClick={() => {
                        setDraftScope(scope);
                        setScopeMenuOpen(false);
                      }}
                      className={cn(
                        "flex items-center justify-between gap-2 rounded-md px-2.5 text-left transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                        mobile ? "min-h-11 text-phone-body" : "min-h-8 text-xs",
                        selected ? "bg-chat-surface-raised font-medium text-chat-foreground" : "text-chat-foreground-secondary",
                      )}
                    >
                      <span>{SCOPE_LABEL[scope]}</span>
                      {selected ? <Check aria-hidden className="size-3.5 shrink-0 text-chat-primary" /> : null}
                    </button>
                  );
                })}
              </div>
            ) : null}
          </div>
          <button
            type="submit"
            data-testid="memory-remember-submit"
            disabled={!draft.trim() || remembering}
            className={cn(
              "ml-auto rounded-md bg-chat-primary px-3 font-medium text-chat-primary-foreground transition-colors hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
              mobile ? "min-h-11 text-phone-body" : "min-h-8 text-xs",
            )}
          >
            {tr("Remember", "기억하기")}
          </button>
        </div>
        <ErrorNote error={rememberError} data-testid="memory-error" className={mobile ? "text-sm" : "text-xs"} />
      </form>
    </div>
  );

  if (embedded) {
    return body;
  }

  if (mobile) {
    return (
      <MobileSheet
        open={open}
        onOpenChange={onOpenChange}
        title={tr("Synced memory", "동기화된 메모리")}
        ariaLabel={tr("Synced memory", "동기화된 메모리")}
        closeAriaLabel={tr("Close synced memory", "동기화된 메모리 닫기")}
        testId="synced-memory-sheet"
        fullHeight
      >
        {body}
      </MobileSheet>
    );
  }

  return (
    <div
      role="dialog"
      aria-label={tr("Synced memory", "동기화된 메모리")}
      className="flex flex-col gap-3 rounded-xl border border-chat-border bg-chat-surface p-3 text-chat-foreground"
    >
      <div className="flex items-center justify-between gap-2">
        <h3 className="text-[13px] font-semibold text-chat-foreground">{tr("Synced memory", "동기화된 메모리")}</h3>
        <button
          type="button"
          aria-label={tr("Close synced memory", "동기화된 메모리 닫기")}
          data-testid="memory-close"
          onClick={() => onOpenChange(false)}
          className="flex size-7 items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <X aria-hidden className="size-4" />
        </button>
      </div>
      {body}
    </div>
  );
}
