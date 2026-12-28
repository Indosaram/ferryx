// The supervisor chat: thread list, a feed that merges turns with the host's supervisor events
// (questions, live handling, automatic actions) by time, runtime stamp pills, folded children, the
// synced memory drawer, and the shared chat workspace/composer (`MobileChatWorkspace` +
// `ChatDensityProvider`) with requestId-idempotent sends. New threads run on the harness chosen in
// Settings > Agents > Supervisor; the composer picks the access mode, the chat's harness, model and
// effort, and images for models that read them.
// Desktop draws the threads as a fixed left column beside the chat; the phone shows the list, then
// one thread. The desktop workspace and the phone panel both render it.
import { Brain, ChevronDown, CornerLeftUp, Gauge, Plus, Shield, ShieldAlert, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { createPortal } from "react-dom";

import { cn } from "../../lib/cn";
import { openExternal, safeExternalUrl } from "../../lib/externalLinks";
import { DEFAULT_BOT_ID } from "../../lib/supervisorBots";
import { observeSupervisorChatEvent, setSupervisorDecisions } from "../../lib/supervisorMoodStore";
import { usePaneChatPreferences } from "../../lib/usePaneChatPreferences";
import { useVoiceConversation } from "../../lib/useVoiceConversation";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { type DecisionShelfItem } from "../../remote/chat/DockedDecisionShelf";
import { type ChatAttachment, type ChatWorkItem, type ToolStatus } from "../../remote/chat/MobileChatComponents";
import { MobileSheet } from "../../remote/chat/MobileSheet";
import { imageActionHandlers } from "../../remote/chat/messages/imageActions";
import {
  adoptDraft,
  draftRevocation,
  dropUnconfirmed,
  keepUnconfirmed,
  loadDraft,
  loadUnconfirmed,
  onDraftsRevoked,
  otherHostTargets,
  saveDraft,
  type SupervisorDraftTarget as DraftTarget,
  type UnconfirmedSend,
} from "../../remote/chat/composer/draftStorage";
import { formatDurationCompact } from "../../remote/chat/useLiveStopwatch";
import { useStreamingTurn } from "../../remote/chat/useStreamingTurn";
import { encodeTurnAttachment, newRequestId, type SupervisorChatClient } from "../../lib/supervisorChat";
import {
  CHAT_ATTACHMENTS_NOT_QUEUEABLE,
  CHAT_OFFLINE,
  CHAT_OUTBOX_FULL,
  chatEventTouchesThread,
  isDeferredTurn,
  MAX_TURN_IMAGE_BYTES,
  MAX_TURN_IMAGES,
  SUPERVISOR_STANDBY,
  TURN_IN_PROGRESS,
  type ChatError,
  type ErrorAction,
  type HarnessView,
  type OutboxList,
  type PermissionMode,
  type SupervisorThread,
  type SupervisorToolCall,
  type ThreadDetail,
  type TurnAttachment,
} from "../../lib/supervisorChatTypes";
import { readModelFavorites, writeModelFavorites } from "../../lib/supervisorModelFavorites";
import { elapsedLabel } from "../../lib/supervisorPanel/timeFormat";
import { chatDensityClasses, ChatDensityProvider } from "../../remote/chat/ChatDensityContext";
import { isImageFile } from "../../remote/chat/composer/composerLimits";
import type { MobileChatMessageProps } from "../../remote/chat/MobileChatMessage";
import { MobileChatWorkspace } from "../../remote/chat/MobileChatWorkspace";
import { VoiceConversationButton } from "../supervisor/VoiceConversationButton";
import { StatusGlyph } from "../supervisorPanel/StatusGlyph";
import { SupervisorAvatar } from "../supervisorPanel/SupervisorAvatar";
import { SupervisorMark } from "../supervisorPanel/StatusLine";
import { Button } from "../ui/button";
import {
  chatView,
  forgetOpenConversation,
  holdsUnsent,
  keepOpenConversation,
  listedBot,
  moveStagedImages,
  onStagedImages,
  openConversation,
  ownSends,
  safeCreateObjectUrl,
  safeRevokeObjectUrl,
  setStagedImages,
  stagedImages,
} from "./composerKeep";
import { FoldedChildrenSection } from "./FoldedChildrenSection";
import { RuntimeStampPill } from "./RuntimeStampPill";
import {
  effortLabel,
  HarnessLogo,
  modelLabel,
  pickerHarnesses,
  resolveEffort,
  SupervisorEffortPicker,
  SupervisorModelPicker,
  type StagedImage,
} from "./SupervisorModelPicker";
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
  /** Supervisor events (questions, live handling, automatic actions) merged into the feed by time. */
  readonly feed?: readonly ChatFeedEntry[];
  /** Desktop: the top of the thread column (who the supervisor is and how it is doing). */
  readonly sidebarHeader?: ReactNode;
  /** Desktop: extra controls at the end of the chat's top bar. */
  readonly headerActions?: ReactNode;
  /** Notices under the top bar (paused, read-only, a stalled session). */
  readonly banner?: ReactNode;
  /** Desktop: room left of the thread column's header for the window controls. */
  readonly sidebarInsetPx?: number;
  /** The Live (voice conversation) control, drawn as the composer's primary button while the draft is empty. */
  readonly composerActions?: ReactNode;
  /** Voice port for the Live conversation button, routed directly through `client.sendTurn` on the active thread. */
  readonly voicePort?: VoiceCallPort | null;
  /** Pending decisions (approvals, questions, goal contracts) pinned directly above the composer. */
  readonly decisionItems?: readonly DecisionShelfItem[];
  /** Outbox queue cap shown in the CHAT_OUTBOX_FULL banner (default 200). */
  readonly outboxCap?: number;
  /** Host scope for persisted drafts (defaults to "local"). */
  readonly hostId?: string;
  /** What serves the bot: its computer and the state of the link to it (defaults to `hostId`, null while not known). */
  readonly serving?: string | null;
  /** True when the supervisor holder is currently unreachable / offline. */
  readonly offline?: boolean;
  /** Whether this chat surface is visible/active for window-level Find hotkey scoping (defaults to true). */
  readonly active?: boolean;
  /** Desktop compact/embedded layout (e.g. narrow sidebar): omits the 264px thread sidebar for a header thread picker. */
  readonly compact?: boolean;
  /** Mobile: omit the empty "New chat" header when a parent host already renders its own header. */
  readonly hideEmptyThreadHeader?: boolean;
  /** Route markdown file links in the transcript. */
  readonly onOpenFile?: (path: string, line?: number) => void;
  /** Route external markdown links in the transcript. */
  readonly onOpenExternal?: (url: string) => void;
  /** Optional handler for `ErrorAction` `openSettings` recovery buttons. */
  readonly onOpenSettings?: (section: string) => void;
  /** Optional handler for `ErrorAction` `reconnect` recovery buttons. */
  readonly onReconnect?: (target: string) => void;
  /** The clock thread ages and turn times are read against; defaults to now. */
  readonly nowMs?: number;
  readonly className?: string;
};

/** One supervisor event drawn in the feed at its time. */
export type ChatFeedEntry = {
  readonly key: string;
  readonly atMs: number;
  readonly node: ReactNode;
  /**
   * Still open (a question, a live retry): shown in every thread. Anything else is history and
   * shows only in a thread that already existed when it happened.
   */
  readonly open?: boolean;
};

/** A harness of the composer's selector and one of its models; null is the harness's own default. */
type ModelPick = { readonly harnessId: string; readonly modelId: string | null };

type PendingSend = {
  readonly requestId: string;
  readonly prompt: string;
  readonly threadId: string;
  /** Set with `modelOverride`: the pair becomes the thread's choice. */
  readonly coreHarness: string | null;
  readonly modelOverride: string | null;
  readonly effortOverride: string | null;
  readonly permissionOverride: PermissionMode | null;
  readonly attachments: readonly TurnAttachment[];
  /** The staged images the attachments were read from; a settled send clears them. */
  readonly imageIds: readonly string[];
};

type SendError = {
  readonly threadId: string;
  readonly message: string;
  readonly code: string | null;
  readonly action: ErrorAction | null;
};

/** Where a desktop composer menu is drawn inside the chat panel, in px. */
type PopoverPosition = { readonly bottom: number; readonly width: number; readonly left?: number; readonly right?: number };
const POPOVER_FALLBACK: Record<"access" | "model" | "effort", PopoverPosition> = {
  access: { bottom: 64, left: 16, width: 256 },
  model: { bottom: 64, right: 16, width: 406 },
  effort: { bottom: 64, right: 16, width: 256 },
};
const POPOVER_MARGIN = 8;

type DeferredQueuedRow = {
  readonly requestId: string;
  readonly threadId: string;
  readonly prompt: string;
  /** Outbox reads numbered above this started after the daemon queued the send. */
  readonly outboxTicket: number;
};

type SentTurnImageRecord = {
  readonly threadId: string;
  readonly requestId: string;
  readonly prompt: string;
  readonly attachments: readonly ChatAttachment[];
};

/** Refusals decided before a turn could start. Any other error leaves open whether the send ran. */
const REFUSED_BEFORE_THE_TURN: ReadonlySet<string> = new Set([
  "INVALID_REQUEST", // prompt, effort and images are checked before the turn is stored
  "NOT_FOUND", // the thread is looked up before the turn is stored
  "REQUEST_CONFLICT", // the id belongs to a turn of another thread: this send makes none
  SUPERVISOR_STANDBY, // a machine that does not hold the supervisor runs nothing
  "SUPERVISOR_NOT_HOSTED", // nor does one that hosts no such bot
  "FORBIDDEN", // the caller may not do this at all
  "THREAD_BUSY", // a busy thread takes no new turn
]);
const ALREADY_RAN = "This message had already run. It was not run again.";

const QUEUED_COPY = "Queued, will be delivered automatically";
const DEFAULT_OUTBOX_CAP = 200;
/** One array, so that a surface without a feed keeps its drawn timeline between renders. */
const EMPTY_FEED: readonly ChatFeedEntry[] = [];
/** Composer choices made before any thread is open, carried into the thread the first send starts. */
const NEW_THREAD_KEY = "";

const isPlainText = (file: File) => file.type.split(";")[0]?.trim().toLowerCase() === "text/plain";
const MAX_IMAGE_MB = MAX_TURN_IMAGE_BYTES / (1024 * 1024);

const ACCESS_MODES: Record<PermissionMode, { readonly label: string; readonly description: string }> = {
  supervised: { label: "Supervised", description: "Ask before commands and file changes." },
  full_access: { label: "Full access", description: "Allow commands and edits without prompts." },
  auto: { label: "Auto", description: "Approve routine actions; ask before others." },
  plan: { label: "Plan", description: "Plan only; change nothing." },
};
const OFFERED_ACCESS_MODES: readonly PermissionMode[] = ["supervised", "full_access"];

/** A new thread is named after the first message, cut at a word near 60 characters. */
function threadTitleFrom(prompt: string): string {
  const line = prompt.split("\n")[0]?.trim() ?? "";
  if (line.length <= 60) return line;
  const cut = line.slice(0, 60);
  const space = cut.lastIndexOf(" ");
  return `${(space > 30 ? cut.slice(0, space) : cut).trimEnd()}…`;
}

function parsedMs(iso: string): number {
  const ms = Date.parse(iso);
  return Number.isFinite(ms) ? ms : 0;
}

function renderQueuedBubble(requestId: string, prompt: string, mobile: boolean, queueLabel: string | null, userRowClass: string) {
  return (
    <div
      data-testid="chat-queued-turn"
      data-request-id={requestId}
      className={cn("ml-auto flex flex-col items-end gap-1", userRowClass)}
    >
      <p
        className={cn(
          "max-w-full whitespace-pre-wrap break-words bg-chat-user-bubble/60 text-chat-foreground leading-[1.6]",
          mobile ? "rounded-2xl px-3.5 py-2.5 text-base" : "rounded-2xl px-3.5 py-2 text-sm",
        )}
      >
        {prompt}
      </p>
      <span className="inline-flex items-center gap-1.5 px-1 text-[11px] text-chat-foreground-secondary">
        <StatusGlyph state="idle" className="size-3" />
        <span role="status">{QUEUED_COPY}</span>
        {queueLabel ? <span>· {queueLabel}</span> : null}
      </span>
    </div>
  );
}

/** The bot's machine has no route to stop a reply. */
const STOP_UNSUPPORTED =
  "The computer running this bot has an older Ferryx that can't stop a reply. The reply goes on there; update Ferryx on it to stop replies from here.";

/** Map hub `SupervisorToolCall` records onto `MobileChatMessage`'s segmented tool-call strips. */
function toChatWorkItems(toolCalls: readonly SupervisorToolCall[]): ChatWorkItem[] {
  return toolCalls.map((call) => {
    const failed = call.ok === false || call.status === "error" || call.status === "failed";
    const running = !failed && (call.status === "running" || call.status === "pending" || call.status === "in_progress");
    const status: ToolStatus = failed ? "error" : running ? "running" : "success";
    const verb = running ? "Running" : failed ? "Couldn't run" : "Ran";
    const label = call.summary ? `${verb} ${call.name} · ${call.summary}` : `${verb} ${call.name}`;
    return {
      kind: "tool",
      toolName: call.name,
      summary: label,
      command: call.summary ?? undefined,
      status,
      workKey: call.callId,
    };
  });
}

function sameTarget(a: DraftTarget, b: DraftTarget): boolean {
  return a.hostId === b.hostId && a.supervisorId === b.supervisorId && a.threadId === b.threadId;
}

/** What a refused send tells the person, chosen by the refusal's code. */
function sendErrorCopy(error: ChatError): string {
  if (error.userMessage) return error.userMessage;
  switch (error.code) {
    case TURN_IN_PROGRESS:
      return "The supervisor is still answering in this thread. Try again when it finishes.";
    case CHAT_OUTBOX_FULL:
      return "Too many messages are waiting to be delivered. Discard one or wait for the supervisor to come back.";
    case CHAT_ATTACHMENTS_NOT_QUEUEABLE:
      return "Images can't be queued while the supervisor is unreachable. Send again when it's back.";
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
  feed = EMPTY_FEED,
  sidebarHeader,
  headerActions,
  banner,
  sidebarInsetPx = 0,
  composerActions,
  voicePort = null,
  decisionItems,
  outboxCap = DEFAULT_OUTBOX_CAP,
  hostId = "local",
  serving = hostId,
  offline = false,
  active = true,
  compact = false,
  hideEmptyThreadHeader = false,
  onOpenFile,
  onOpenExternal,
  onOpenSettings,
  onReconnect,
  nowMs,
  className,
}: SupervisorChatSurfaceProps) {
  const mobile = variant === "mobile";
  const dc = chatDensityClasses(variant);
  const chatPreferences = usePaneChatPreferences();
  const imageActions = useMemo(() => imageActionHandlers(), []);
  const supervisorKey = client.botId ?? DEFAULT_BOT_ID;
  const view = chatView(variant, compact);
  const [initialKept] = useState(() => (threadId === undefined ? openConversation(supervisorKey, view, serving) : null));
  const initialSelected = threadId ?? (initialKept || null);
  /** The conversation this view opened instead of the latest. */
  const keptThread = useRef(initialKept);
  /**
   * False while the thread was only opened automatically and nothing told what serves the bot: which
   * thread to open is decided at the first answer, unless the owner picks, writes or sends before it.
   */
  const decided = useRef(serving !== null || threadId !== undefined || initialKept !== null);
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
  const [accessByThread, setAccessByThread] = useState<Readonly<Record<string, PermissionMode>>>({});
  const [pickByThread, setPickByThread] = useState<Readonly<Record<string, ModelPick>>>({});
  const [effortByThread, setEffortByThread] = useState<Readonly<Record<string, string>>>({});
  const [outbox, setOutbox] = useState<OutboxList | null>(null);
  const [outboxError, setOutboxError] = useState<string | null>(null);
  const [discardingId, setDiscardingId] = useState<string | null>(null);
  // Choosing a bot mounts a new surface for it, so what was typed for that bot comes back here.
  const [draft, setDraft] = useState(() =>
    typeof window === "undefined"
      ? ""
      : adoptDraft(window.localStorage, { hostId, supervisorId: supervisorKey, threadId: initialSelected ?? NEW_THREAD_KEY }).text,
  );
  const images = useSyncExternalStore(onStagedImages, () => stagedImages(supervisorKey, selectedId ?? NEW_THREAD_KEY));
  // The send in flight is not yet "unconfirmed"; the stored ones are read again on every change.
  const [sendingId, setSendingId] = useState<string | null>(null);
  const [unconfirmedRevision, setUnconfirmedRevision] = useState(0);
  const [runningTurn, setRunningTurn] = useState<{ readonly threadId: string; readonly requestId: string } | null>(null);
  const [stopError, setStopError] = useState<{ readonly threadId: string; readonly message: string } | null>(null);
  const [sending, setSending] = useState(false);
  /** What happened to the last send, and the thread it was for: another thread does not show it. */
  const [sendError, setSendError] = useState<SendError | null>(null);
  const [deferredQueued, setDeferredQueued] = useState<DeferredQueuedRow | null>(null);
  const [memoryOpen, setMemoryOpen] = useState(false);
  const [composerMenu, setComposerMenu] = useState<"access" | "model" | "effort" | null>(null);
  const [sheetHost, setSheetHost] = useState<Element | null>(null);
  const [popoverStyle, setPopoverStyle] = useState<PopoverPosition | null>(null);
  const [threadPickerOpen, setThreadPickerOpen] = useState(false);
  const [attachNote, setAttachNote] = useState<string | null>(null);
  const [favorites, setFavorites] = useState<readonly string[]>(readModelFavorites);
  const [sentTurnImages, setSentTurnImages] = useState<readonly SentTurnImageRecord[]>([]);
  const sentTurnImagesRef = useRef(sentTurnImages);
  sentTurnImagesRef.current = sentTurnImages;
  const mainPanelRef = useRef<HTMLDivElement>(null);
  const accessTriggerRef = useRef<HTMLButtonElement | null>(null);
  const modelTriggerRef = useRef<HTMLButtonElement | null>(null);
  const effortTriggerRef = useRef<HTMLButtonElement | null>(null);
  const popoverRef = useRef<HTMLDivElement | null>(null);
  const threadPickerRef = useRef<HTMLDivElement | null>(null);
  const detailTicket = useRef(0);
  const threadsTicket = useRef(0);
  const outboxTicket = useRef(0);
  /** Set while the outbox refuses sends: the entries known at the refusal, then those of the latest read. */
  const outboxFullSince = useRef<{ entries: readonly string[] | null } | null>(null);
  const outboxRef = useRef(outbox);
  outboxRef.current = outbox;
  const sendingRef = useRef(false);

  useEffect(() => {
    if (mobile || composerMenu === null) {
      setPopoverStyle(null);
      return;
    }
    const updatePosition = () => {
      const container = mainPanelRef.current;
      const trigger = { access: accessTriggerRef, model: modelTriggerRef, effort: effortTriggerRef }[composerMenu].current;
      if (!container || !trigger) return;
      const containerRect = container.getBoundingClientRect();
      const triggerRect = trigger.getBoundingClientRect();
      if (containerRect.width === 0 && containerRect.height === 0) {
        setPopoverStyle(POPOVER_FALLBACK[composerMenu]);
        return;
      }
      const bottom = Math.max(12, Math.round(containerRect.bottom - triggerRect.top + 8));
      // The panel can be narrower than the menu: it shrinks to fit and stays between both edges.
      const width = Math.min(POPOVER_FALLBACK[composerMenu].width, containerRect.width - 2 * POPOVER_MARGIN);
      const wanted = composerMenu === "access" ? triggerRect.left : triggerRect.right - width;
      const left = Math.min(wanted - containerRect.left, containerRect.width - width - POPOVER_MARGIN);
      setPopoverStyle({ bottom, width, left: Math.max(POPOVER_MARGIN, Math.round(left)) });
    };
    updatePosition();
    window.addEventListener("resize", updatePosition);
    return () => window.removeEventListener("resize", updatePosition);
  }, [composerMenu, mobile]);

  useEffect(() => {
    if (composerMenu === null || mobile) return;
    const onPointer = (event: PointerEvent) => {
      const target = event.target as Node;
      if (
        popoverRef.current?.contains(target) ||
        accessTriggerRef.current?.contains(target) ||
        modelTriggerRef.current?.contains(target) ||
        effortTriggerRef.current?.contains(target)
      ) {
        return;
      }
      setComposerMenu(null);
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      setComposerMenu(null);
      if (popoverRef.current?.contains(document.activeElement)) {
        (composerMenu === "effort" ? effortTriggerRef : composerMenu === "model" ? modelTriggerRef : accessTriggerRef).current?.focus();
      }
    };
    document.addEventListener("pointerdown", onPointer);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onPointer);
      document.removeEventListener("keydown", onKey);
    };
  }, [composerMenu, mobile]);

  useEffect(() => {
    if (!threadPickerOpen) return;
    const onPointer = (event: PointerEvent) => {
      if (threadPickerRef.current && !threadPickerRef.current.contains(event.target as Node)) {
        setThreadPickerOpen(false);
      }
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") setThreadPickerOpen(false);
    };
    document.addEventListener("pointerdown", onPointer);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onPointer);
      document.removeEventListener("keydown", onKey);
    };
  }, [threadPickerOpen]);

  const shownIn = useRef({ view, serving });
  shownIn.current = { view, serving };
  // Whose conversation this is: once the view is gone, a stand-in id may have become a bot's.
  const gone = useRef(false);
  useEffect(() => {
    gone.current = false;
    return () => {
      gone.current = true;
    };
  }, []);
  const ownerId = useCallback((supervisorId: string) => (gone.current ? listedBot(supervisorId) : supervisorId), []);
  const remember = useCallback((threadId: string) => {
    decided.current = true;
    const target = draftTargetRef.current;
    keepOpenConversation({ ...target, supervisorId: ownerId(target.supervisorId), threadId }, shownIn.current.view, shownIn.current.serving);
  }, [ownerId]);
  const applySelection = useCallback((id: string | null, automatic = false) => {
    selectedRef.current = id;
    setSelectedId(id);
    if (id === null) forgetOpenConversation(draftTargetRef.current.supervisorId, shownIn.current.view);
    // Whether the thread shown before should come back is not decided until it is known what serves the bot.
    else if (!automatic || shownIn.current.serving !== null) remember(id);
  }, [remember]);

  // What this view opened on, a link's thread included, is what it shows from here on.
  useEffect(() => {
    if (!decided.current) {
      // An automatic choice is not remembered: it would replace the thread that may have to come back.
      if (serving === null && selectedRef.current) return;
      if (serving !== null) {
        decided.current = true;
        const kept = openConversation(supervisorKey, view, serving);
        if (kept !== null) {
          keptThread.current = kept;
          autoOpened.current = true;
          const next = kept || null;
          if (next !== selectedRef.current) {
            applySelection(next);
            onThreadChangeRef.current?.(next);
          }
        }
      }
    }
    const shown = selectedRef.current ?? NEW_THREAD_KEY;
    if (shown || holdsUnsent({ ...draftTargetRef.current, threadId: shown })) remember(shown);
    else if (serving !== null) forgetOpenConversation(supervisorKey, view);
  }, [applySelection, remember, serving, supervisorKey, view]);

  const selectThread = useCallback(
    (id: string | null) => {
      autoOpened.current = true;
      decided.current = true;
      applySelection(id);
      setThreadPickerOpen(false);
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
    // The host names the thread this view opened itself.
    if (next !== selectedRef.current) applySelection(next);
  }, [applySelection, threadId]);

  // Read through refs so a thread switch does not re-create the loader and refetch everything.
  const threadIdProp = useRef(threadId);
  threadIdProp.current = threadId;
  const onThreadChangeRef = useRef(onThreadChange);
  onThreadChangeRef.current = onThreadChange;
  // The first list lands in the latest conversation once; after that, going back stays back. A new
  // chat that was being written before the view was drawn anew stays open too.
  const autoOpened = useRef(initialKept === NEW_THREAD_KEY);
  useEffect(() => {
    if (initialKept) onThreadChangeRef.current?.(initialKept);
  }, [initialKept]);

  const reloadThreads = useCallback(async () => {
    const ticket = ++threadsTicket.current;
    const result = await client.listThreads({ topLevelOnly: true, ...(projectBinding ? { projectBinding } : {}) });
    if (ticket !== threadsTicket.current) return;
    setThreadsLoading(false);
    if (result.ok) {
      setThreads(result.value.threads);
      setThreadsError(null);
      // Lands in the latest conversation unless the host opens a thread itself.
      const latest = result.value.threads[0];
      if (!autoOpened.current && latest) {
        autoOpened.current = true;
        if (threadIdProp.current === undefined && selectedRef.current === null) {
          applySelection(latest.threadId, true);
          onThreadChangeRef.current?.(latest.threadId);
        }
      }
    } else {
      setThreadsError(result.error.message);
    }
  }, [applySelection, client, projectBinding]);

  // The supervisor moved to another computer, which has this thread too: the unconfirmed sends follow.
  const bringUnconfirmed = useCallback((id: string) => {
    const to: DraftTarget = { ...draftTargetRef.current, threadId: id };
    let moved = false;
    for (const from of otherHostTargets(window.localStorage, to)) {
      const stored = loadUnconfirmed(window.localStorage, from);
      if (stored.length === 0) continue;
      for (const send of stored) keepUnconfirmed(window.localStorage, to, send);
      dropUnconfirmed(window.localStorage, from, stored.map((send) => send.requestId));
      moved = true;
    }
    for (const [requestId, own] of ownSends) {
      if (own.target.supervisorId !== to.supervisorId || own.target.threadId !== id || own.target.hostId === to.hostId) continue;
      ownSends.set(requestId, { ...own, target: to });
      moved = true;
    }
    if (moved) setUnconfirmedRevision((revision) => revision + 1);
  }, []);

  const reloadDetail = useCallback(
    async (id: string) => {
      const ticket = ++detailTicket.current;
      const result = await client.threadDetail(id);
      if (ticket !== detailTicket.current || selectedRef.current !== id) return;
      if (result.ok) {
        bringUnconfirmed(id);
        setDetail(result.value);
        setDetailError(null);
        // A reply still running after its send answered is over once the thread says so.
        if (!sendingRef.current && !result.value.turns.some((turn) => turn.status === "running")) {
          setRunningTurn((turn) => (turn?.threadId === id ? null : turn));
        }
      } else if (
        id === keptThread.current &&
        result.error.code === "NOT_FOUND" &&
        !draftRef.current &&
        !holdsUnsent({ ...draftTargetRef.current, threadId: id })
      ) {
        // This computer does not have it and nothing is being written there: open the latest instead.
        autoOpened.current = false;
        applySelection(null);
        onThreadChangeRef.current?.(null);
        void reloadThreads();
      } else {
        setDetailError(result.error.message);
      }
    },
    [applySelection, bringUnconfirmed, client, reloadThreads],
  );

  const clearOutboxFull = useCallback(() => {
    outboxFullSince.current = null;
    setSendError((error) => (error?.code === CHAT_OUTBOX_FULL ? null : error));
  }, []);

  const reloadOutbox = useCallback(async () => {
    const ticket = ++outboxTicket.current;
    const result = await client.outboxList();
    if (ticket !== outboxTicket.current) return;
    if (result.ok) {
      setOutbox(result.value);
      setOutboxError(null);
      // An entry that left the full outbox made room.
      const full = outboxFullSince.current;
      if (full) {
        const ids = result.value.entries.map((entry) => entry.requestId);
        if (ids.length === 0 || full.entries?.some((id) => !ids.includes(id))) clearOutboxFull();
        else full.entries = ids;
      }
      // A queued answer means the send was already in the outbox, so a later read without it
      // means it was delivered or discarded: the stand-in row has nothing left to stand in for.
      setDeferredQueued((row) =>
        row && ticket > row.outboxTicket && !result.value.entries.some((entry) => entry.requestId === row.requestId)
          ? null
          : row,
      );
    } else if (result.error.status === 404) {
      // An older Ferryx has no outbox: nothing is queued there.
      setOutbox(null);
      setOutboxError(null);
    } else {
      setOutboxError(result.error.message);
    }
  }, [clearOutboxFull, client]);

  // Read again when the holder comes back: what failed while it was away must not stay on screen.
  const holderUnavailable = Boolean(holderUnavailableReason);
  const wasUnavailable = useRef(holderUnavailable);
  const [reconnects, setReconnects] = useState(0);
  useEffect(() => {
    if (wasUnavailable.current && !holderUnavailable) {
      setReconnects((count) => count + 1);
      if (selectedRef.current) void reloadDetail(selectedRef.current);
    }
    wasUnavailable.current = holderUnavailable;
  }, [holderUnavailable, reloadDetail]);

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
      } else {
        setHarnessError(result.error.message);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, reloadThreads, reloadOutbox, reconnects]);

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
      observeSupervisorChatEvent(supervisorKey, event);
      if (
        event.kind === "memoryChanged" ||
        event.kind === "turnDelta" ||
        event.kind === "activityChanged" ||
        event.kind === "toolCallUpdated"
      ) {
        return;
      }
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
  }, [client, reloadDetail, reloadOutbox, reloadThreads, supervisorKey]);

  useEffect(() => {
    if (decisionItems === undefined) return;
    setSupervisorDecisions(supervisorKey, decisionItems.length);
  }, [decisionItems, supervisorKey]);

  const threadKey = selectedId ?? NEW_THREAD_KEY;

  // Target-scoped draft persistence across bot and thread switches (T2).
  const draftTarget = useMemo<DraftTarget>(
    () => ({ hostId, supervisorId: supervisorKey, threadId: threadKey }),
    [hostId, supervisorKey, threadKey],
  );
  const draftTargetRef = useRef(draftTarget);
  draftTargetRef.current = draftTarget;
  const lastDraftTarget = useRef(draftTarget);
  useEffect(() => {
    const storage = typeof window !== "undefined" ? window.localStorage : null;
    const previous = lastDraftTarget.current;
    if (!sameTarget(previous, draftTarget)) {
      lastDraftTarget.current = draftTarget;
      draftTargetRef.current = draftTarget;
      if (storage && previous.supervisorId === draftTarget.supervisorId && previous.threadId === draftTarget.threadId) {
        // Only the holder changed: the conversation is the same, so what is being written stays.
        const typed = draftRef.current;
        const kept = loadDraft(storage, draftTarget).text;
        const text = typed && kept && typed !== kept ? `${kept}\n${typed}` : typed || kept;
        saveDraft(storage, draftTarget, { text, attachments: [] });
        saveDraft(storage, previous, { text: "", attachments: [] });
        setDraft(text);
        if (draftTarget.threadId) void reloadDetail(draftTarget.threadId);
        return;
      }
      if (storage) {
        setDraft(adoptDraft(storage, draftTarget).text);
      } else {
        setDraft("");
      }
    }
  }, [draftTarget, reloadDetail]);
  // The computer refused this device or the account signed out: nothing written here is stored again.
  useEffect(
    () =>
      onDraftsRevoked((revokes) => {
        const target = draftTargetRef.current;
        if (!revokes(target.hostId)) return;
        setDraft("");
        setStagedImages(target, []);
        setUnconfirmedRevision((revision) => revision + 1);
      }),
    [],
  );

  const draftRef = useRef(draft);
  draftRef.current = draft;

  // A sent message leaves the composer and the stored draft at the moment it is sent: what is typed
  // while the reply runs is a new message, and the surface may be gone (another bot chosen) before the
  // answer arrives, when a stored copy would offer the same message again.
  // The holder is read when the target is used: the supervisor may move while a send is open.
  const storedTarget = (threadId: string): DraftTarget => ({ hostId: draftTargetRef.current.hostId, supervisorId: ownerId(supervisorKey), threadId });
  const clearStoredDraft = (threadId: string) => {
    if (typeof window !== "undefined") saveDraft(window.localStorage, storedTarget(threadId), { text: "", attachments: [] });
  };
  // Read at the render a send starts from: once the drafts were wiped (sign-out), its text is not stored again.
  const revocation = draftRevocation(hostId);
  /** Puts a refused message back under the bot and thread it was sent from, above anything typed since. */
  const restoreDraft = (threadId: string, text: string) => {
    if (typeof window === "undefined" || revocation !== draftRevocation(hostId)) return;
    const withNewer = (newer: string) => (newer ? `${text}\n${newer}` : text);
    const target = storedTarget(threadId);
    saveDraft(window.localStorage, target, { text: withNewer(loadDraft(window.localStorage, target).text), attachments: [] });
    const shown = draftTargetRef.current;
    if (shown.supervisorId !== supervisorKey || shown.threadId !== threadId) return;
    setDraft(withNewer);
    remember(threadId);
  };
  const handleDraftChange = useCallback(
    (next: string) => {
      setDraft(next);
      remember(draftTargetRef.current.threadId);
      if (typeof window === "undefined") return;
      saveDraft(window.localStorage, draftTargetRef.current, { text: next, attachments: [] });
    },
    [remember],
  );

  // Live streaming TurnDelta + ActivityState + idempotent cancelTurn (T4).
  const stream = useStreamingTurn({
    client,
    supervisorId: supervisorKey,
    threadId: selectedId,
    connected: !offline,
    onReconcile: () => {
      const current = selectedRef.current;
      if (current) void reloadDetail(current);
      void reloadThreads();
    },
  });

  // The reply this view may stop: the one it sent (its request id stays known when the bot's
  // machine sends no live events here), else the one streaming in.
  const ownTurn = runningTurn?.threadId === selectedId ? runningTurn.requestId : null;
  const stoppable = ownTurn ?? (stream.isStreaming ? stream.activeRequestId : null);
  const stopTurn = async () => {
    if (!selectedId || !stoppable) return;
    setStopError(null);
    const result = await stream.cancelTurn(selectedId, stoppable);
    if (!result) return;
    if (!result.ok) {
      setStopError({ threadId: selectedId, message: result.error.status === 404 ? STOP_UNSUPPORTED : result.error.message });
    } else if (result.value.status === "not_running") {
      setStopError({ threadId: selectedId, message: "There is no running reply to stop. It may have just finished." });
    } else {
      forget(selectedId, [stoppable]);
    }
  };

  const defaultHarness = harnesses.find((harness) => harness.core) ?? null;
  const threadHarness =
    selectedId === null ? defaultHarness : detail ? (harnesses.find((harness) => harness.id === detail.thread.harnessId) ?? null) : null;
  const threadAccess = selectedId === null ? defaultHarness?.permissionMode : detail?.thread.permissionMode;
  const accessMode: PermissionMode = accessByThread[threadKey] ?? threadAccess ?? "supervised";
  const offered = useMemo(() => pickerHarnesses(threadHarness), [threadHarness]);
  const picksCore = Boolean(threadHarness?.core && threadHarness.coreHarnesses?.length);
  const pick = pickByThread[threadKey];
  const storedHarnessId = selectedId === null ? null : (detail?.thread.coreHarness ?? null);
  const composerHarness = offered.find((item) => item.id === (pick?.harnessId ?? storedHarnessId)) ?? offered[0] ?? null;
  // Only the choices the harness takes, when the hub says which.
  const takenModes = composerHarness?.permissionModes ?? [];
  const accessModes = takenModes.length > 0 ? OFFERED_ACCESS_MODES.filter((mode) => takenModes.includes(mode)) : OFFERED_ACCESS_MODES;
  // The thread keeps its stored mode (no op changes it); a different choice rides on every send.
  const accessKnown = threadAccess !== undefined || accessByThread[threadKey] !== undefined;
  const permissionOverride = selectedId !== null && accessKnown && accessMode !== threadAccess ? accessMode : null;
  // The model the hub runs a reply on when the send names none; without one the composer shows the
  // harness's first listed model, and sends it so the reply runs on what is shown.
  const storedModel = selectedId === null ? null : (detail?.thread.modelOverride ?? null);
  // A thread's model belongs to the harness it was picked on.
  const hubModel =
    (storedHarnessId === null || storedHarnessId === composerHarness?.id ? storedModel : null) ?? composerHarness?.defaultModel ?? null;
  const modelId = (pick ? pick.modelId : hubModel) ?? composerHarness?.defaultModel ?? composerHarness?.models[0]?.id ?? null;
  const composerModel = composerHarness?.models.find((model) => model.id === modelId) ?? null;
  const imagesAccepted = composerModel?.images ?? composerHarness?.images ?? false;
  const pickedEffort = effortByThread[threadKey] ?? null;
  const composerEffort = resolveEffort(composerModel, pickedEffort ?? (selectedId === null ? null : (detail?.thread.effortOverride ?? null)));
  // A choice the hub does not hold yet goes whole: harness, model and effort replace the thread's.
  const chosen =
    pick !== undefined ||
    hubModel === null ||
    (picksCore && (pickedEffort !== null || (storedHarnessId !== null && storedHarnessId !== composerHarness?.id)));
  const nextRun = {
    coreHarness: chosen && picksCore ? (composerHarness?.id ?? null) : null,
    modelOverride: chosen ? modelId : null,
    effortOverride: composerEffort,
  };

  // Sent-turn preview URLs live while viewing the thread they were sent in, and are revoked on thread switch or unmount.
  useEffect(() => {
    setSentTurnImages((current) => {
      const stale = current.filter((record) => record.threadId !== selectedId);
      if (stale.length === 0) return current;
      for (const record of stale) {
        for (const att of record.attachments) safeRevokeObjectUrl(att.url);
      }
      return current.filter((record) => record.threadId === selectedId);
    });
  }, [selectedId]);
  useEffect(
    () => () => {
      for (const record of sentTurnImagesRef.current) {
        for (const att of record.attachments) safeRevokeObjectUrl(att.url);
      }
    },
    [],
  );

  const dropSentTurnImages = useCallback((requestId: string) => {
    setSentTurnImages((current) => {
      const match = current.find((record) => record.requestId === requestId);
      if (!match) return current;
      for (const att of match.attachments) safeRevokeObjectUrl(att.url);
      return current.filter((record) => record.requestId !== requestId);
    });
  }, []);

  const createThread = async (title?: string): Promise<string | null> => {
    if (creating || readOnly || holderUnavailableReason) return null;
    setCreating(true);
    setCreateError(null);
    const permissionMode = accessByThread[NEW_THREAD_KEY];
    const result = await client.createThread({
      ...(projectBinding ? { projectBinding } : {}),
      ...(permissionMode ? { permissionMode } : {}),
      ...(title ? { title } : {}),
    });
    setCreating(false);
    if (!result.ok) {
      setCreateError(result.error.message);
      return null;
    }
    const thread = result.value;
    // A send opened this thread: its images, and text typed while it opened, follow it there.
    if (title && typeof window !== "undefined") {
      moveStagedImages(storedTarget(NEW_THREAD_KEY), storedTarget(thread.threadId));
      const typed = loadDraft(window.localStorage, storedTarget(NEW_THREAD_KEY));
      if (typed.text) {
        saveDraft(window.localStorage, storedTarget(thread.threadId), typed);
        clearStoredDraft(NEW_THREAD_KEY);
      }
    }
    setThreads((current) => [thread, ...current.filter((t) => t.threadId !== thread.threadId)]);
    selectThread(thread.threadId);
    return thread.threadId;
  };

  const forget = (threadId: string, requestIds: readonly string[]) => {
    if (typeof window === "undefined") return;
    for (const id of requestIds) {
      const own = ownSends.get(id);
      if (own) dropUnconfirmed(window.localStorage, own.target, [id]);
      ownSends.delete(id);
    }
    dropUnconfirmed(window.localStorage, storedTarget(threadId), requestIds);
    setUnconfirmedRevision((revision) => revision + 1);
  };

  /**
   * `retry`: this id already went out and may have run. No answer to a retry can unsay that, and the
   * composer's text is not part of it.
   */
  const runSend = async (
    send: PendingSend,
    options: { readonly retry?: boolean } = {},
  ): Promise<string> => {
    const retry = options.retry ?? false;
    if (sendingRef.current || readOnly) {
      if (!retry) {
        dropSentTurnImages(send.requestId);
        restoreDraft(send.threadId, send.prompt);
      }
      return "";
    }
    sendingRef.current = true;
    if (typeof window !== "undefined") {
      const earlier =
        ownSends.get(send.requestId)?.send ??
        loadUnconfirmed(window.localStorage, storedTarget(send.threadId)).find((item) => item.requestId === send.requestId);
      const kept: UnconfirmedSend = {
        requestId: send.requestId,
        prompt: send.prompt,
        coreHarness: send.coreHarness,
        modelOverride: send.modelOverride,
        effortOverride: send.effortOverride,
        permissionOverride: send.permissionOverride,
        hadImages: earlier?.hadImages ?? send.attachments.length > 0,
        sentAt: earlier?.sentAt ?? new Date().toISOString(),
      };
      if (revocation === draftRevocation(hostId)) {
        ownSends.set(send.requestId, { target: storedTarget(send.threadId), send: kept, images: send });
        keepUnconfirmed(window.localStorage, storedTarget(send.threadId), kept);
      }
    }
    setSendingId(send.requestId);
    setSending(true);
    setRunningTurn({ threadId: send.threadId, requestId: send.requestId });
    setStopError(null);
    outboxFullSince.current = null;
    setSendError(null);
    const result = await client.sendTurn(send.threadId, {
      prompt: send.prompt,
      requestId: send.requestId,
      ...(send.coreHarness ? { coreHarness: send.coreHarness } : {}),
      ...(send.modelOverride ? { modelOverride: send.modelOverride } : {}),
      ...(send.effortOverride ? { effortOverride: send.effortOverride } : {}),
      ...(send.permissionOverride ? { permissionOverride: send.permissionOverride } : {}),
      ...(send.attachments.length > 0 ? { attachments: send.attachments } : {}),
    });
    sendingRef.current = false;
    setSending(false);
    setSendingId(null);
    const stillRunning = result.ok
      ? isDeferredTurn(result.value) && result.value.status === "running"
      : result.error.code === TURN_IN_PROGRESS;
    if (!stillRunning) setRunningTurn(null);
    // The sent images leave the composer; the text left it when it was sent.
    const releaseComposer = () => {
      if (send.imageIds.length === 0) return;
      const target = storedTarget(send.threadId);
      const staged = stagedImages(target.supervisorId, send.threadId);
      setStagedImages(target, staged.filter((image) => !send.imageIds.includes(image.id)));
    };
    if (!result.ok) {
      if (!retry && REFUSED_BEFORE_THE_TURN.has(result.error.code)) {
        // It did not run: the text is the composer's again, and nothing is left to retry.
        forget(send.threadId, [send.requestId]);
        dropSentTurnImages(send.requestId);
        restoreDraft(send.threadId, send.prompt);
      } else {
        // It may have run: it stays in the thread as unconfirmed, with its images, until the thread
        // shows it. Left in the composer, Send would run it a second time under a new id.
        releaseComposer();
        if (selectedRef.current === send.threadId) void reloadDetail(send.threadId);
      }
      setSendError({
        threadId: send.threadId,
        message: sendErrorCopy(result.error),
        code: result.error.code,
        action: result.error.action ?? null,
      });
      if (result.error.code === CHAT_OUTBOX_FULL) {
        outboxFullSince.current = { entries: outboxRef.current?.entries.map((entry) => entry.requestId) ?? null };
        void reloadOutbox();
      }
      return "";
    }
    const answer = result.value;
    forget(send.threadId, [send.requestId]);
    if (isDeferredTurn(answer) === false && answer.replayed) {
      setSendError({ threadId: send.threadId, message: ALREADY_RAN, code: null, action: null });
    }
    setDeferredQueued(null);
    const settled = !isDeferredTurn(answer);
    if (settled && answer.status === "error") {
      setSendError({ threadId: send.threadId, message: answer.error ?? "The supervisor turn failed.", code: null, action: null });
    }
    // A queued or running send is no longer pending: it lives in the outbox or the thread feed.
    // A settled send (completed, or a turn that errored) spent its key and is never retried.
    releaseComposer();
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
    return settled ? (answer.assistantTurn?.content ?? "") : "";
  };

  const recordSentImages = (targetThreadId: string, requestId: string, prompt: string, staged: readonly StagedImage[]) => {
    if (staged.length === 0) return;
    const previews: ChatAttachment[] = staged.map((image) => ({
      id: `${requestId}:${image.id}`,
      name: image.file.name,
      type: image.file.type || "image/png",
      url: safeCreateObjectUrl(image.file) ?? undefined,
    }));
    setSentTurnImages((current) => [...current, { threadId: targetThreadId, requestId, prompt, attachments: previews }]);
  };

  const submit = async () => {
    if (sending || readOnly) return;
    const prompt = draft.trim();
    if (!prompt) return;
    const staged = images;
    if (offline && staged.length > 0) {
      setSendError({
        threadId: threadKey,
        message: `${CHAT_ATTACHMENTS_NOT_QUEUEABLE}: Attachments can't be queued while offline. Your draft and attachments are kept.`,
        code: CHAT_ATTACHMENTS_NOT_QUEUEABLE,
        action: null,
      });
      return;
    }
    if (staged.length > 0 && !imagesAccepted) return;
    const imageIds = staged.map((image) => image.id);
    const sentFrom = threadKey;
    remember(sentFrom);
    clearStoredDraft(sentFrom);
    setDraft("");
    let attachments: readonly TurnAttachment[];
    try {
      attachments = await Promise.all(staged.map((image) => encodeTurnAttachment(image.file)));
    } catch {
      setSendError({ threadId: sentFrom, message: "Couldn't read an attached image. Remove it and try again.", code: null, action: null });
      restoreDraft(sentFrom, prompt);
      return;
    }
    const requestId = newRequestId();
    if (!selectedId) {
      // Sending with no thread open starts one named after the message.
      const created = await createThread(threadTitleFrom(prompt));
      if (!created) {
        restoreDraft(sentFrom, prompt);
        return;
      }
      setAccessByThread(({ [NEW_THREAD_KEY]: _carried, ...rest }) => rest);
      setPickByThread(({ [NEW_THREAD_KEY]: carried, ...rest }) => (carried ? { ...rest, [created]: carried } : rest));
      setEffortByThread(({ [NEW_THREAD_KEY]: carried, ...rest }) => (carried ? { ...rest, [created]: carried } : rest));
      recordSentImages(created, requestId, prompt, staged);
      void runSend({ requestId, prompt, threadId: created, ...nextRun, permissionOverride: null, attachments, imageIds });
      return;
    }
    recordSentImages(selectedId, requestId, prompt, staged);
    void runSend({
      requestId,
      prompt,
      threadId: selectedId,
      ...nextRun,
      permissionOverride,
      attachments,
      imageIds,
    });
  };

  const sendVoiceTurn = async (text: string): Promise<string> => {
    const prompt = text.trim();
    if (!prompt || readOnly) return "";
    const currentThreadId = selectedRef.current;
    // What was said is kept in the composer whenever it cannot be sent.
    if (sendingRef.current) {
      restoreDraft(currentThreadId ?? NEW_THREAD_KEY, prompt);
      return "";
    }
    remember(currentThreadId ?? NEW_THREAD_KEY);
    const requestId = newRequestId();
    if (!currentThreadId) {
      const created = await createThread(threadTitleFrom(prompt));
      if (!created) {
        restoreDraft(NEW_THREAD_KEY, prompt);
        return "";
      }
      setAccessByThread(({ [NEW_THREAD_KEY]: _carried, ...rest }) => rest);
      setPickByThread(({ [NEW_THREAD_KEY]: carried, ...rest }) => (carried ? { ...rest, [created]: carried } : rest));
      setEffortByThread(({ [NEW_THREAD_KEY]: carried, ...rest }) => (carried ? { ...rest, [created]: carried } : rest));
      return runSend({ requestId, prompt, threadId: created, ...nextRun, permissionOverride: null, attachments: [], imageIds: [] });
    }
    return runSend({
      requestId,
      prompt,
      threadId: currentThreadId,
      ...nextRun,
      permissionOverride,
      attachments: [],
      imageIds: [],
    });
  };

  const surfaceVoice = useVoiceConversation({
    port: readOnly ? null : voicePort,
    send: sendVoiceTurn,
  });

  const cycleAccessMode = useCallback(() => {
    if (readOnly) return;
    const idx = accessModes.indexOf(accessMode);
    const next = accessModes[(idx + 1) % accessModes.length] ?? "supervised";
    setAccessByThread((current) => ({ ...current, [threadKey]: next }));
  }, [accessMode, accessModes, readOnly, threadKey]);

  const stageFiles = useCallback(
    (files: readonly File[]) => {
      if (readOnly) return;
      // A reply reads images only. A long pasted text arrives as a text file: it goes in the message.
      for (const file of files.filter(isPlainText)) {
        const reader = new FileReader();
        reader.onerror = () => setAttachNote(`Couldn't read ${file.name}.`);
        reader.onload = () => {
          const text = String(reader.result);
          handleDraftChange(draftRef.current ? `${draftRef.current}\n${text}` : text);
        };
        reader.readAsText(file);
      }
      const picked = files.filter(isImageFile);
      const fitting = picked.filter((file) => file.size <= MAX_TURN_IMAGE_BYTES);
      const room = Math.max(0, MAX_TURN_IMAGES - images.length);
      const staged = fitting.slice(0, room);
      const refused = files.find((file) => !isImageFile(file) && !isPlainText(file));
      setAttachNote(
        refused
          ? `${refused.name} was not attached: only images can be.`
          : staged.length < picked.length
            ? `Up to ${MAX_TURN_IMAGES} images, ${MAX_IMAGE_MB} MB each.`
            : null,
      );
      if (staged.length === 0) return;
      remember(draftTargetRef.current.threadId);
      setStagedImages(draftTargetRef.current, [
        ...images,
        ...staged.map((file, index) => ({
          id: `${Date.now()}-${index}-${file.name}`,
          file,
          url: safeCreateObjectUrl(file) ?? "",
        })),
      ]);
    },
    [readOnly, handleDraftChange, images, remember],
  );

  const removeImage = useCallback((id: string) => {
    setAttachNote(null);
    const target = draftTargetRef.current;
    setStagedImages(target, stagedImages(target.supervisorId, target.threadId).filter((image) => image.id !== id));
  }, []);

  const toggleFavorite = useCallback((key: string) => {
    setFavorites((current) => {
      const next = current.includes(key) ? current.filter((entry) => entry !== key) : [...current, key];
      writeModelFavorites(next);
      return next;
    });
  }, []);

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
    clearOutboxFull();
    await reloadOutbox();
  };

  const outboxEntries = outbox?.entries ?? [];
  const outboxCount = outboxEntries.length;
  const outboxFull = sendError?.code === CHAT_OUTBOX_FULL || outboxCount >= outboxCap;
  const discardTarget = useMemo(() => {
    if (outboxEntries.length === 0) return null;
    const byOldest = (a: (typeof outboxEntries)[number], b: (typeof outboxEntries)[number]) =>
      parsedMs(a.createdAt) - parsedMs(b.createdAt);
    const failedSorted = outboxEntries.filter((entry) => entry.state === "failed").sort(byOldest);
    if (failedSorted.length > 0) return failedSorted[0]!;
    return [...outboxEntries].sort(byOldest)[0] ?? null;
  }, [outboxEntries]);

  const now = nowMs ?? Date.now();
  const selectedThreadInList = selectedId ? (threads.find((t) => t.threadId === selectedId) ?? null) : null;
  const title = detail?.thread.title ?? selectedThreadInList?.title ?? (selectedId ? "" : "New chat");
  // The drawn messages are built from these: a new array on every key press would draw the whole thread again.
  const threadOutbox = useMemo(
    () => (selectedId && outbox ? outbox.entries.filter((entry) => entry.threadId === selectedId) : []),
    [outbox, selectedId],
  );
  const queuedEntries = useMemo(() => threadOutbox.filter((entry) => entry.state === "queued"), [threadOutbox]);
  const failedEntries = threadOutbox.filter((entry) => entry.state === "failed");
  const unconfirmed = useMemo(() => {
    if (selectedId === null || typeof window === "undefined") return [];
    const target: DraftTarget = { hostId, supervisorId: supervisorKey, threadId: selectedId };
    const stored = loadUnconfirmed(window.localStorage, target);
    const unsaved = [...ownSends.values()]
      .filter((own) => sameTarget(own.target, target) && !stored.some((item) => item.requestId === own.send.requestId))
      .map((own) => own.send);
    return [...stored, ...unsaved];
  }, [hostId, selectedId, supervisorKey, unconfirmedRevision, sendingId]);
  // A send the thread or the queue shows is confirmed.
  const shownIds = [
    ...(detail && detail.thread.threadId === selectedId ? detail.turns.map((turn) => turn.requestId) : []),
    ...(outbox?.entries ?? []).map((entry) => entry.requestId),
  ];
  const confirmed = unconfirmed.filter((send) => shownIds.includes(send.requestId)).map((send) => send.requestId);
  const confirmedKey = confirmed.join("\n");
  useEffect(() => {
    if (selectedId && confirmedKey) forget(selectedId, confirmedKey.split("\n"));
  }, [confirmedKey, selectedId]);
  const openSends = unconfirmed.filter((send) => !confirmed.includes(send.requestId));

  const retry = (send: UnconfirmedSend, threadId: string) => {
    const images = ownSends.get(send.requestId)?.images ?? { attachments: [], imageIds: [] };
    remember(threadId);
    void runSend({ ...send, ...images, coreHarness: send.coreHarness ?? null, threadId }, { retry: true });
  };

  const localQueued =
    deferredQueued &&
    deferredQueued.threadId === selectedId &&
    !(outbox?.entries ?? []).some((entry) => entry.requestId === deferredQueued.requestId)
      ? deferredQueued
      : null;
  const queueLabel = queueMachineLabel ?? outbox?.machineId ?? null;
  const newThreadDisabled = creating || readOnly || Boolean(holderUnavailableReason);
  const parentThreadId = detail?.thread.parentThreadId ?? null;
  // The phone opens the empty conversation when there are no chats yet: the first message starts one.
  const noChats = !threadsLoading && threads.length === 0 && !threadsError;
  const showList = !mobile || (selectedId === null && !noChats);
  const showMain = !mobile || selectedId !== null || noChats;
  const turns = useMemo(() => (selectedId !== null && detail ? detail.turns : []), [detail, selectedId]);

  // Turns and supervisor events in one timeline; equal times keep turns first.
  const timeline = useMemo(() => {
    const rows: { key: string; atMs: number; order: number; turn?: (typeof turns)[number]; node?: ReactNode }[] = [];
    turns.forEach((turn, index) => rows.push({ key: "turn:" + turn.turnId, atMs: parsedMs(turn.createdAt), order: index, turn }));
    const since = detail && selectedId !== null ? parsedMs(detail.thread.createdAt) : Number.POSITIVE_INFINITY;
    feed.forEach((entry, index) => {
      if (entry.open || entry.atMs >= since) rows.push({ key: "feed:" + entry.key, atMs: entry.atMs, order: turns.length + index, node: entry.node });
    });
    return rows.sort((a, b) => a.atMs - b.atMs || a.order - b.order);
  }, [turns, feed, detail, selectedId]);

  const textSm = mobile ? "text-sm" : "text-xs";

  const newThreadButton = (
    <Button
      type="button"
      size="sm"
      variant={mobile ? "default" : "outline"}
      data-testid="chat-new-thread"
      disabled={newThreadDisabled}
      onClick={() => void createThread()}
      className={cn(
        mobile
          ? "min-h-11 bg-chat-primary text-phone-body text-chat-primary-foreground hover:bg-chat-primary/90"
          : "h-8 w-full justify-start gap-2 border-chat-border bg-transparent px-2.5 text-[13px] font-medium text-chat-foreground hover:bg-chat-row-hover",
      )}
    >
      <Plus aria-hidden className="size-4" />
      {creating ? "Starting…" : "New chat"}
    </Button>
  );

  const threadNotices = (
    <>
      {holderUnavailableReason ? (
        <p role="status" data-testid="chat-new-thread-reason" className={cn("text-chat-foreground-secondary", textSm)}>
          {holderUnavailableReason}
        </p>
      ) : null}
      {readOnly ? (
        <p role="status" data-testid="chat-readonly" className={cn("text-chat-foreground-secondary", textSm)}>
          Read-only view: sending is disabled.
        </p>
      ) : null}
      {createError ? (
        <p role="alert" data-testid="chat-create-error" className={cn("text-chat-danger", textSm)}>
          {createError}
        </p>
      ) : null}
      {threadsError ? (
        <div className="flex flex-col gap-1">
          <p role="alert" data-testid="chat-threads-error" className={cn("text-chat-danger", textSm)}>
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
    </>
  );

  const threadRows = (
    <>
      {threadsLoading && threads.length === 0 && !threadsError ? (
        <div role="status" aria-label="Loading threads" className={cn("flex flex-col gap-1.5", !mobile && "px-1")}>
          {[0, 1, 2].map((i) => (
            <span key={i} className="h-7 animate-pulse rounded-md bg-chat-surface-raised motion-reduce:animate-none" />
          ))}
        </div>
      ) : null}
      {!threadsLoading && threads.length === 0 && !threadsError && !holderUnavailableReason ? (
        <p data-testid="chat-threads-empty" className={cn("px-2 text-chat-foreground-secondary", textSm)}>
          No chats yet. Your first message starts one.
        </p>
      ) : null}
      {!threadsLoading && threads.length === 0 && holderUnavailableReason ? (
        <div
          role="status"
          data-testid="chat-empty-holder-unreachable"
          className="flex flex-col gap-2 rounded-lg border border-chat-border bg-chat-surface-raised p-2.5"
        >
          <p className={cn("font-medium text-chat-foreground", textSm)}>
            No chats available while the holder is unreachable
          </p>
          <p className={cn("text-chat-foreground-secondary", textSm)}>
            New threads are disabled until it reconnects, while synced memory remains usable.
          </p>
          <button
            type="button"
            data-testid="chat-empty-open-memory"
            onClick={() => setMemoryOpen(true)}
            className={cn(
              "self-start rounded-md border border-chat-border bg-chat-surface px-2.5 font-medium text-chat-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              mobile ? "min-h-11 text-phone-body" : "min-h-7 text-xs",
            )}
          >
            Open synced memory
          </button>
        </div>
      ) : null}
      {threads.length > 0 ? (
        <ul data-testid="chat-thread-list" aria-label="Threads" className="flex min-h-0 flex-col gap-0.5">
          {threads.map((thread) => {
            const selected = selectedId === thread.threadId;
            const age = now - parsedMs(thread.updatedAt);
            return (
              <li key={thread.threadId}>
                <button
                  type="button"
                  data-testid="chat-thread-row"
                  data-thread-id={thread.threadId}
                  aria-current={selected ? "true" : undefined}
                  onClick={() => selectThread(thread.threadId)}
                  className={cn(
                    "flex w-full min-w-0 items-center gap-2 rounded-md px-2.5 text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                    mobile ? "min-h-12 text-phone-body" : "min-h-8 text-[13px]",
                    selected ? "bg-chat-surface-raised font-medium text-chat-foreground" : "text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground",
                  )}
                >
                  <span className="min-w-0 flex-1 truncate">{thread.title}</span>
                  {age > 0 ? (
                    <span className={cn("shrink-0 tabular-nums text-chat-foreground-tertiary", mobile ? "text-xs" : "text-[11px]")}>
                      {age < 60_000 ? "now" : elapsedLabel(age)}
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

  const memoryButton = (
    <Button
      type="button"
      size="sm"
      variant="ghost"
      data-testid="chat-memory-button"
      aria-label="Synced memory"
      title="Synced memory"
      aria-expanded={memoryOpen}
      onClick={() => setMemoryOpen((value) => !value)}
      className={cn(
        "shrink-0 gap-1.5 text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground",
        mobile ? "min-h-11 min-w-11 text-phone-body" : "h-8 px-2 text-xs",
      )}
    >
      <Brain aria-hidden className="size-4" />
      <span className={mobile || compact ? "sr-only" : ""}>Memory</span>
    </Button>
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

  const efforts = composerModel?.efforts ?? [];
  const hasImages = images.length > 0;
  const modelText = composerModel ? modelLabel(composerModel) : modelId;
  const modelName = modelText ?? "This model";
  const access = ACCESS_MODES[accessMode];
  const AccessIcon = accessMode === "full_access" ? ShieldAlert : Shield;
  const controlClass = mobile ? "h-11 min-w-11" : "h-7 min-w-7";

  const sentPrompts = useMemo(
    () => turns.filter((turn) => turn.role === "user" && turn.content.trim().length > 0).map((turn) => turn.content),
    [turns],
  );

  const workspaceMessages = useMemo<MobileChatMessageProps[]>(() => {
    const items: MobileChatMessageProps[] = [];
    const matchedSentIds = new Set<string>();
    for (const row of timeline) {
      if (row.turn) {
        const turn = row.turn;
        const at = parsedMs(turn.createdAt);
        if (turn.role === "user") {
          const localMatch =
            (turn.requestId
              ? sentTurnImages.find((rec) => rec.threadId === selectedId && rec.requestId === turn.requestId)
              : undefined) ??
            sentTurnImages.find(
              (rec) => rec.threadId === selectedId && !matchedSentIds.has(rec.requestId) && rec.prompt === turn.content,
            );
          if (localMatch) matchedSentIds.add(localMatch.requestId);
          const turnAttachments: ChatAttachment[] | undefined =
            turn.attachments && turn.attachments.length > 0
              ? turn.attachments.map((att, index) => ({
                  id: `${turn.turnId}:att:${index}`,
                  name: att.name,
                  type: att.mediaType,
                  url: att.url ?? localMatch?.attachments[index]?.url,
                }))
              : localMatch && localMatch.attachments.length > 0
                ? [...localMatch.attachments]
                : undefined;
          items.push({
            id: turn.turnId,
            role: "user",
            content: turn.content,
            timestamp: at > 0 ? at : undefined,
            attachments: turnAttachments,
            turnTestId: "chat-turn",
            turnStatus: turn.status,
          });
        } else {
          const turnToolCalls = turn.toolCalls && turn.toolCalls.length > 0 ? toChatWorkItems(turn.toolCalls) : undefined;
          const hasFailedTool = turnToolCalls?.some((item) => item.kind === "tool" && item.status === "error") ?? false;
          const settledWorkDuration =
            turnToolCalls && !hasFailedTool
              ? (turn.durationMs != null
                  ? formatDurationCompact(turn.durationMs, false)
                  : `${turnToolCalls.length} ${turnToolCalls.length === 1 ? "tool" : "tools"}`)
              : undefined;
          const cancelledEmpty = turn.status === "cancelled" && !turn.content.trim();
          items.push({
            id: turn.turnId,
            role: "assistant",
            content: turn.content,
            timestamp: at > 0 ? at : undefined,
            toolCalls: turnToolCalls,
            durationLabel: settledWorkDuration,
            turnTestId: "chat-turn",
            turnStatus: turn.status,
            headerSlot: (
              <div className="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs text-chat-foreground-secondary">
                <SupervisorMark className="size-5 rounded-md" />
                <span className="font-semibold text-chat-foreground">Supervisor</span>
                {turn.status === "running" ? (
                  <span className="inline-flex items-center gap-1">
                    <StatusGlyph state="working" className="size-3.5" />
                    <span role="status" data-testid="chat-turn-status">Running…</span>
                  </span>
                ) : null}
                {turn.status === "cancelled" ? (
                  <span className="inline-flex items-center gap-1">
                    <StatusGlyph state="idle" className="size-3.5" />
                    <span data-testid="chat-turn-status" className="text-chat-foreground-secondary">Stopped</span>
                  </span>
                ) : null}
                {turn.status === "error" ? (
                  <span className="inline-flex items-center gap-1">
                    <StatusGlyph state="failed" className="size-3.5" />
                    <span data-testid="chat-turn-status" className="text-chat-danger">Failed</span>
                  </span>
                ) : null}
              </div>
            ),
            footerSlot:
              (turn.status === "error" && turn.error) || cancelledEmpty || turn.stamp ? (
                <div className="flex flex-col gap-1">
                  {turn.status === "error" && turn.error ? (
                    <p role="alert" className={cn("text-chat-danger", textSm)}>
                      {turn.error}
                    </p>
                  ) : null}
                  {cancelledEmpty ? (
                    <p role="status" className={cn("text-chat-foreground-secondary", textSm)}>
                      Stopped before it finished.
                    </p>
                  ) : null}
                  {turn.stamp ? (
                    <div className="pt-0.5">
                      <RuntimeStampPill stamp={turn.stamp} harnesses={harnesses} durationMs={turn.durationMs} compact={mobile} />
                    </div>
                  ) : null}
                </div>
              ) : undefined,
          });
        }
      } else if (row.node !== undefined) {
        items.push({
          id: row.key,
          role: "system",
          content: "",
          turnTestId: "chat-feed-event",
          customContent: row.node,
        });
      }
    }
    if (localQueued) {
      items.push({
        id: `queued:local:${localQueued.requestId}`,
        role: "user",
        content: localQueued.prompt,
        customContent: renderQueuedBubble(localQueued.requestId, localQueued.prompt, mobile, queueLabel, dc.userRow),
      });
    }
    for (const entry of queuedEntries) {
      items.push({
        id: `queued:${entry.requestId}`,
        role: "user",
        content: entry.prompt,
        customContent: renderQueuedBubble(entry.requestId, entry.prompt, mobile, queueLabel, dc.userRow),
      });
    }
    return items;
  }, [dc.userRow, localQueued, mobile, queuedEntries, queueLabel, selectedId, sentTurnImages, textSm, timeline]);

  const streamingToolCalls = useMemo(
    () => (stream.streamingToolCalls.length > 0 ? toChatWorkItems(stream.streamingToolCalls) : undefined),
    [stream.streamingToolCalls],
  );

  const streamingMessage: MobileChatMessageProps | null =
    stream.isStreaming || stream.streamingText || streamingToolCalls
      ? {
          id: "streaming-turn",
          role: "assistant",
          content: stream.streamingText,
          toolCalls: streamingToolCalls,
          isStreaming: true,
          activityState: stream.activityState,
          activityLabel: stream.activityLabel,
          turnTestId: "chat-streaming-turn",
          turnStatus: "running",
          headerSlot: (
            <div className="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs text-chat-foreground-secondary">
              <SupervisorAvatar supervisorId={supervisorKey} size={20} className="size-5 rounded-md" />
              <span className="font-semibold text-chat-foreground">Supervisor</span>
            </div>
          ),
        }
      : null;

  const messages: MobileChatMessageProps[] = [
    ...workspaceMessages,
    ...openSends.map((send) => ({
      id: `unconfirmed:${send.requestId}`,
      role: "user" as const,
      content: send.prompt,
      customContent: (
        <div data-testid={send.requestId === sendingId ? "chat-sending-turn" : "chat-unconfirmed-turn"} data-request-id={send.requestId} className={cn("ml-auto flex flex-col items-end gap-1", dc.userRow)}>
          <p className={cn("max-w-full whitespace-pre-wrap break-words rounded-2xl bg-chat-user-bubble/60 px-3.5 leading-[1.6] text-chat-foreground", mobile ? "py-2.5 text-base" : "py-2 text-sm")}>
            {send.prompt}
          </p>
          <span role="status" className="px-1 text-[11px] text-chat-foreground-secondary">
            {send.requestId === sendingId
              ? "Sending…"
              : send.hadImages && !ownSends.get(send.requestId)?.images.attachments.length
                ? "Not confirmed: it may have run. Add the images again to send it anew."
                : "Not confirmed: it may have run."}
          </span>
          {send.requestId === sendingId ? null : <span className="flex gap-2">
            {readOnly || (send.hadImages && !ownSends.get(send.requestId)?.images.attachments.length) ? null : (
              <Button type="button" size="sm" variant="outline" data-testid="chat-retry" disabled={sending} onClick={() => retry(send, selectedId!)} className={cn(mobile && "min-h-11 text-phone-body")}>
                Retry
              </Button>
            )}
            <Button type="button" size="sm" variant="ghost" data-testid="chat-unconfirmed-dismiss" onClick={() => forget(selectedId!, [send.requestId])} className={cn(mobile && "min-h-11 text-phone-body")}>
              Dismiss
            </Button>
          </span>}
        </div>
      ),
    })),
    ...(streamingMessage ? [streamingMessage] : []),
  ];

  const streamHeader: ReactNode =
    selectedId !== null &&
    detail &&
    detail.turns.length === 0 &&
    queuedEntries.length === 0 &&
    failedEntries.length === 0 &&
    localQueued === null &&
    openSends.length === 0 &&
    streamingMessage === null ? (
      <p data-testid="chat-turns-empty" className={cn("py-6 text-center text-chat-foreground-tertiary", textSm)}>
        No messages in this chat yet.
      </p>
    ) : undefined;

  const emptyState: ReactNode =
    selectedId === null ? (
      holderUnavailableReason && !threadsLoading && threads.length === 0 ? (
        <div
          data-testid="chat-no-thread-unreachable"
          className="flex flex-col items-center gap-3 px-6 pt-[18vh] text-center"
        >
          <SupervisorMark className="size-10 rounded-xl" />
          <p className={cn("font-semibold text-chat-foreground", mobile ? "text-phone-title" : "text-base")}>
            No chats yet — holder unreachable
          </p>
          <p className={cn("max-w-sm text-chat-foreground-secondary", textSm)}>
            Creating a new thread is disabled while the supervisor&apos;s computer is unreachable. Synced memory remains usable.
          </p>
          <button
            type="button"
            data-testid="chat-no-thread-open-memory"
            onClick={() => setMemoryOpen(true)}
            className={cn(
              "rounded-lg border border-chat-border bg-chat-surface-raised px-3.5 font-medium text-chat-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              mobile ? "min-h-11 text-phone-body" : "min-h-8 text-xs",
            )}
          >
            Open synced memory
          </button>
        </div>
      ) : (
        <div data-testid="chat-no-thread" className="flex flex-col items-center gap-3 px-6 pt-[18vh] text-center">
          <SupervisorMark className="size-10 rounded-xl" />
          <p className={cn("font-semibold text-chat-foreground", mobile ? "text-phone-title" : "text-base")}>
            What should the supervisor do?
          </p>
          <p className={cn("max-w-sm text-chat-foreground-secondary", textSm)}>
            It watches your agents on every computer, answers what it can and asks you here when it can&apos;t.
          </p>
        </div>
      )
    ) : detail === null && !detailError ? (
      <div role="status" aria-label="Loading conversation" className="flex flex-col gap-4 py-6">
        {[0, 1].map((i) => (
          <span
            key={i}
            className={cn(
              "h-12 animate-pulse rounded-xl bg-chat-surface-raised motion-reduce:animate-none",
              i === 0 ? "ml-auto w-1/2" : "w-3/4",
            )}
          />
        ))}
      </div>
    ) : null;

  const streamFooter =
    failedEntries.length > 0 ||
    (outboxError && !threadsError && !holderUnavailable) ||
    (selectedId !== null && detail && detail.children.length > 0) ? (
      <div className="flex flex-col gap-4">
        {failedEntries.length > 0 || (outboxError && !threadsError && !holderUnavailable) ? (
          <div data-testid="chat-outbox" className="flex flex-col gap-1.5">
            {failedEntries.map((entry) => (
              <div
                key={entry.requestId}
                data-testid="chat-outbox-failed"
                data-request-id={entry.requestId}
                className={cn("ml-auto flex flex-col items-end gap-1", dc.userRow)}
              >
                <p
                  className={cn(
                    "whitespace-pre-wrap break-words bg-chat-user-bubble/60 text-chat-foreground leading-[1.6]",
                    mobile ? "rounded-2xl px-3.5 py-2.5 text-base" : "rounded-2xl px-3.5 py-2 text-sm",
                  )}
                >
                  {entry.prompt}
                </p>
                <div className="flex flex-wrap items-center justify-end gap-2">
                  <StatusGlyph state="failed" className="size-3.5" />
                  <p role="alert" data-testid="chat-outbox-error" className={cn("text-chat-danger", textSm)}>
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
            {outboxError && !threadsError && !holderUnavailable ? (
              <p role="alert" data-testid="chat-outbox-list-error" className={cn("text-chat-danger", textSm)}>
                {outboxError}
              </p>
            ) : null}
          </div>
        ) : null}
        {selectedId !== null && detail && detail.children.length > 0 ? (
          <FoldedChildrenSection items={detail.children} onOpenChild={selectThread} variant={variant} />
        ) : null}
      </div>
    ) : undefined;

  const outboxFullBanner = outboxFull ? (
    <div
      role="alert"
      data-testid="chat-outbox-full-banner"
      className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-chat-border bg-chat-surface-raised px-3 py-2"
    >
      <div className="min-w-0 flex-1">
        <p className={cn("font-medium text-chat-foreground", textSm)}>
          Outbox full ({outboxCount} / {outboxCap})
        </p>
        <p className={cn("text-chat-foreground-secondary", textSm)}>
          Discard an older or failed queued message before sending another.
        </p>
      </div>
      {discardTarget ? (
        <button
          type="button"
          data-testid="chat-outbox-discard-oldest"
          disabled={Boolean(discardingId)}
          onClick={() => void discardOutbox(discardTarget.requestId)}
          className={cn(
            "shrink-0 rounded-lg border border-chat-border bg-chat-surface px-3 font-medium text-chat-danger transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
            mobile ? "min-h-11 text-phone-body" : "min-h-8 text-xs",
          )}
        >
          {discardTarget.state === "failed" ? "Discard oldest/failed" : "Discard oldest"}
        </button>
      ) : null}
    </div>
  ) : null;

  const handleErrorAction = (action: ErrorAction) => {
    if (action.kind === "link") {
      const safeUrl = safeExternalUrl(action.url);
      if (!safeUrl) return;
      if (onOpenExternal) onOpenExternal(safeUrl);
      else void openExternal(safeUrl);
      return;
    }
    if (action.kind === "reconnect") {
      if (onReconnect) {
        onReconnect(action.target);
      } else {
        void reloadThreads();
        if (selectedRef.current) void reloadDetail(selectedRef.current);
      }
      return;
    }
    if (action.kind === "openSettings") {
      if (onOpenSettings) {
        onOpenSettings(action.section);
      } else if (typeof window !== "undefined") {
        window.dispatchEvent(new CustomEvent("ferryx:open-settings", { detail: { section: action.section } }));
      }
    }
  };

  const shownSendError = sendError?.threadId === threadKey ? sendError : null;
  const sendErrorAction = shownSendError?.action ?? null;
  const shownStopError = stopError?.threadId === selectedId ? stopError : null;
  const composerToolbar =
    outboxFullBanner || shownSendError || shownStopError || (harnessError && !threadsError && !holderUnavailable) ? (
      <div className={cn("mx-auto flex w-full flex-col gap-1.5 pb-1.5", dc.columnWidth, mobile && "px-4")}>
        {outboxFullBanner}
        {shownStopError ? (
          <p role="alert" data-testid="chat-stop-error" className={cn("px-1 text-chat-danger", textSm)}>
            {shownStopError.message}
          </p>
        ) : null}
        {shownSendError ? (
          <div className="flex flex-wrap items-center gap-2 px-1">
            <p role="alert" data-testid="chat-send-error" className={cn("min-w-0 flex-1 text-chat-danger", textSm)}>
              {shownSendError.message}
            </p>
            {sendErrorAction ? (
              <Button
                type="button"
                size="sm"
                variant="outline"
                data-testid="chat-error-action"
                data-action-kind={sendErrorAction.kind}
                onClick={() => handleErrorAction(sendErrorAction)}
                className={cn(
                  "shrink-0 border-chat-border bg-chat-surface-raised text-chat-foreground hover:bg-chat-row-hover",
                  mobile ? "min-h-11 text-phone-body" : "h-7 text-xs",
                )}
              >
                {sendErrorAction.label}
              </Button>
            ) : null}
          </div>
        ) : null}
        {harnessError && !threadsError && !holderUnavailable ? (
          <p role="alert" data-testid="chat-harness-error" className={cn("px-1 text-chat-danger", textSm)}>
            {harnessError}
          </p>
        ) : null}
      </div>
    ) : undefined;

  const composerCardHeader = hasImages ? (
    <ul data-testid="chat-composer-attachments" aria-label="Attached images" className="flex flex-wrap gap-1.5 px-3.5 pt-3">
      {images.map((image) => (
        <li
          key={image.id}
          data-testid="chat-composer-attachment"
          className="flex h-9 max-w-[200px] items-center gap-2 rounded-lg border border-chat-border bg-chat-surface-raised py-1 pl-1 pr-1.5"
        >
          <img src={image.url} alt="" className="size-7 shrink-0 rounded-md object-cover" />
          <span className="min-w-0 flex-1 truncate text-xs text-chat-foreground">{image.file.name}</span>
          <button
            type="button"
            aria-label={`Remove ${image.file.name}`}
            onClick={() => removeImage(image.id)}
            className="flex size-5 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            <X aria-hidden className="size-3" />
          </button>
        </li>
      ))}
    </ul>
  ) : undefined;

  const composerCardNotice =
    hasImages && !imagesAccepted ? (
      <p role="status" data-testid="chat-composer-attach-note" className="px-4 pb-1 text-xs text-chat-foreground-secondary">
        {modelName} can&apos;t read images. Remove them or pick another model to send.
      </p>
    ) : attachNote ? (
      <p role="status" data-testid="chat-composer-attach-note" className="px-4 pb-1 text-xs text-chat-foreground-secondary">
        {attachNote}
      </p>
    ) : undefined;

  const composerLeftControls = (
    <button
      ref={accessTriggerRef}
      type="button"
      data-testid="chat-access-mode"
      data-mode={accessMode}
      aria-label={`Access: ${access.label}`}
      title={mobile ? access.label : access.description}
      aria-haspopup={mobile ? "dialog" : "menu"}
      aria-expanded={composerMenu === "access"}
      disabled={readOnly}
      onClick={(event) => {
        if (mobile) setSheetHost(event.currentTarget.closest(".remote-app-root"));
        setComposerMenu((open) => (open === "access" ? null : "access"));
      }}
      className={cn(
        "flex shrink-0 items-center justify-center gap-1.5 rounded-lg text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
        controlClass,
        mobile || compact ? "px-0" : "px-2",
        accessMode === "full_access" && "text-chat-foreground",
      )}
    >
      <AccessIcon aria-hidden className="size-4" />
      {mobile || compact ? null : <span className="whitespace-nowrap text-xs">{access.label}</span>}
    </button>
  );

  const composerModelTrigger =
    composerHarness && (picksCore || composerHarness.models.length > 0) ? (
      <div className="flex min-w-0 shrink items-center">
        <button
          ref={modelTriggerRef}
          type="button"
          data-testid="chat-model-chip"
          aria-label={`${composerHarness.label}: ${modelText ?? "Default model"}`}
          title={`${composerHarness.label} · ${modelText ?? "Default model"}`}
          aria-haspopup="dialog"
          aria-expanded={composerMenu === "model"}
          disabled={readOnly}
          onClick={(event) => {
            if (mobile) setSheetHost(event.currentTarget.closest(".remote-app-root"));
            setComposerMenu((open) => (open === "model" ? null : "model"));
          }}
          className={cn(
            "flex min-w-0 shrink items-center gap-[5px] rounded-lg text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
            controlClass,
            mobile ? "justify-center px-0" : "px-2",
            composerMenu === "model" && "bg-chat-surface-hover",
            !composerHarness.available && "text-chat-foreground-tertiary",
          )}
        >
          <HarnessLogo logo={composerHarness.logo} className="size-4 shrink-0" />
          {mobile ? null : (
            <span data-testid="chat-model-label" className="min-w-0 truncate text-xs font-medium">
              {modelText ?? composerHarness.label}
            </span>
          )}
        </button>
        {efforts.length > 1 ? (
          <button
            ref={effortTriggerRef}
            type="button"
            data-testid="chat-effort"
            aria-label={`Effort: ${effortLabel(composerEffort)}`}
            title={`Effort: ${effortLabel(composerEffort)}`}
            aria-haspopup="dialog"
            aria-expanded={composerMenu === "effort"}
            disabled={readOnly}
            onClick={(event) => {
              if (mobile) setSheetHost(event.currentTarget.closest(".remote-app-root"));
              setComposerMenu((open) => (open === "effort" ? null : "effort"));
            }}
            className={cn(
              "flex shrink-0 items-center justify-center gap-1 whitespace-nowrap rounded-lg text-xs text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
              controlClass,
              mobile ? "px-0" : "px-1.5",
            )}
          >
            {mobile ? <Gauge aria-hidden className="size-4" /> : composerEffort === null ? "Effort" : effortLabel(composerEffort)}
          </button>
        ) : null}
      </div>
    ) : undefined;

  const accessMenuOptions = (
    <div
      role="menu"
      aria-label="Access mode"
      data-testid="chat-access-menu"
      className={cn(
        "flex flex-col gap-0.5",
        mobile
          ? "w-full p-1"
          : "w-full rounded-xl border border-chat-border bg-chat-surface p-1 shadow-[0_12px_32px_rgba(0,0,0,0.35)]",
      )}
    >
      {accessModes.map((mode) => {
        const Icon = mode === "full_access" ? ShieldAlert : Shield;
        const checked = mode === accessMode;
        return (
          <button
            key={mode}
            type="button"
            role="menuitemradio"
            aria-checked={checked}
            data-testid={`chat-access-option-${mode}`}
            onClick={() => {
              setAccessByThread((current) => ({ ...current, [threadKey]: mode }));
              setComposerMenu(null);
            }}
            className={cn(
              "flex w-full items-start gap-2.5 rounded-lg px-2.5 py-2 text-left transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              checked && "bg-chat-surface-raised",
              mobile && "min-h-11 items-center",
            )}
          >
            <Icon aria-hidden className={cn("size-4 shrink-0 text-chat-foreground-secondary", !mobile && "mt-0.5")} />
            <span className="flex min-w-0 flex-col">
              <span className={cn("font-medium text-chat-foreground", mobile ? "text-[15px]" : "text-[13px]")}>
                {ACCESS_MODES[mode].label}
              </span>
              <span className="text-xs text-chat-foreground-secondary">{ACCESS_MODES[mode].description}</span>
            </span>
          </button>
        );
      })}
    </div>
  );

  const changeEffort = (effort: string) => setEffortByThread((current) => ({ ...current, [threadKey]: effort }));
  const ranOn = storedHarnessId ?? offered[0]?.id;
  const modelPickerElement = composerHarness ? (
    <SupervisorModelPicker
      harnesses={offered}
      selectedHarnessId={composerHarness.id}
      selectedModelId={modelId}
      onSelect={(harnessId, id) => setPickByThread((current) => ({ ...current, [threadKey]: { harnessId, modelId: id } }))}
      effort={composerEffort}
      onEffortChange={changeEffort}
      notice={
        turns.length > 0 && composerHarness.id !== ranOn
          ? `Next message starts a new ${composerHarness.label} session with the recent messages.`
          : null
      }
      favorites={favorites}
      onToggleFavorite={toggleFavorite}
      mobile={mobile}
    />
  ) : null;

  const effortPickerElement = <SupervisorEffortPicker efforts={efforts} effort={composerEffort} onEffortChange={changeEffort} mobile={mobile} />;

  const mobileComposerSheets = mobile ? (
    <>
      <MobileSheet
        open={composerMenu === "access"}
        onOpenChange={(open) => {
          if (!open) setComposerMenu(null);
        }}
        title="Access mode"
        ariaLabel="Access mode"
        testId="chat-access-sheet"
      >
        {composerMenu === "access" ? accessMenuOptions : null}
      </MobileSheet>
      <MobileSheet
        open={composerMenu === "model" && composerHarness !== null}
        onOpenChange={(open) => {
          if (!open) setComposerMenu(null);
        }}
        title="Harness and model"
        ariaLabel="Choose a harness and model"
        testId="chat-model-sheet"
        bodyPadding={false}
      >
        {composerMenu === "model" ? modelPickerElement : null}
      </MobileSheet>
      <MobileSheet
        open={composerMenu === "effort" && efforts.length > 1}
        onOpenChange={(open) => {
          if (!open) setComposerMenu(null);
        }}
        title="Effort"
        ariaLabel="Choose the effort"
        testId="chat-effort-sheet"
        bodyPadding={false}
      >
        {composerMenu === "effort" ? effortPickerElement : null}
      </MobileSheet>
    </>
  ) : null;

  const workspaceBanner =
    banner || detailError ? (
      <div className={cn("mx-auto flex w-full flex-col gap-2", dc.columnWidth, mobile ? "px-4 pt-2" : "px-5 pt-3")}>
        {banner}
        {detailError ? (
          <p role="alert" data-testid="chat-detail-error" className={cn("text-chat-danger", textSm)}>
            {detailError}
          </p>
        ) : null}
      </div>
    ) : undefined;

  const workspaceHeaderActions = (
    <>
      {parentThreadId ? (
        <button
          type="button"
          data-testid="chat-open-parent"
          aria-label="Parent thread"
          title="Parent thread"
          onClick={() => selectThread(parentThreadId)}
          className={cn(
            "shrink-0 rounded-md px-2 text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            mobile ? "min-h-11 text-phone-label" : "h-7 text-xs",
          )}
        >
          {compact && !mobile ? <CornerLeftUp aria-hidden className="size-4" /> : "Parent thread"}
        </button>
      ) : null}
      {memoryButton}
      {headerActions}
    </>
  );

  const compactThreadBar =
    !mobile && compact ? (
      <div
        data-testid="chat-compact-bar"
        className="flex shrink-0 flex-col gap-1.5 border-b border-chat-border bg-chat-screen px-2.5 py-1.5"
      >
        {sidebarHeader}
        <div className="flex items-center gap-1.5">
          <div ref={threadPickerRef} className="relative min-w-0 flex-1">
            <button
              type="button"
              data-testid="chat-thread-picker"
              aria-label={`Thread: ${title || "Chat"}`}
              aria-haspopup="menu"
              aria-expanded={threadPickerOpen}
              onClick={() => setThreadPickerOpen((open) => !open)}
              className="flex h-7 w-full min-w-0 items-center justify-between gap-1.5 rounded-md border border-chat-border bg-chat-surface px-2 text-left text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              <span className="min-w-0 flex-1 truncate">{title || "Chat"}</span>
              <ChevronDown aria-hidden className="size-3.5 shrink-0 text-chat-foreground-tertiary" />
            </button>
            {threadPickerOpen ? (
              <div
                data-testid="chat-thread-picker-menu"
                data-slot="popover-popup"
                data-native-terminal-yield="off"
                className="absolute left-0 right-0 top-full z-40 mt-1 max-h-64 overflow-y-auto rounded-lg border border-chat-border bg-chat-surface p-1.5 shadow-lg scrollbar-sleek"
              >
                {threadRows}
              </div>
            ) : null}
          </div>
          <Button
            type="button"
            size="sm"
            variant="outline"
            data-testid="chat-new-thread"
            aria-label="New chat"
            title="New chat"
            disabled={newThreadDisabled}
            onClick={() => void createThread()}
            className="h-7 shrink-0 gap-1 border-chat-border bg-transparent px-2 text-xs text-chat-foreground hover:bg-chat-row-hover"
          >
            <Plus aria-hidden className="size-3.5" />
            <span>{creating ? "Starting…" : "New"}</span>
          </Button>
        </div>
        {holderUnavailableReason || readOnly || createError || threadsError ? (
          <div className="flex flex-col gap-1">{threadNotices}</div>
        ) : null}
      </div>
    ) : null;

  const emptyPrimaryVoiceAction = !readOnly
    ? (composerActions ?? (surfaceVoice ? <VoiceConversationButton {...surfaceVoice} /> : undefined))
    : undefined;

  const main = (
    <div
      ref={mainPanelRef}
      data-testid="chat-main-panel"
      onKeyDownCapture={(event) => {
        if (readOnly || event.altKey || event.nativeEvent.isComposing) return;
        if ((event.metaKey || event.ctrlKey) && event.shiftKey && (event.key === "A" || event.key === "a")) {
          event.preventDefault();
          cycleAccessMode();
        }
      }}
      className="relative flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen"
    >
      {compactThreadBar}
      {mobile ? null : memoryDrawer}
      <MobileChatWorkspace
        active={active}
        messages={messages}
        sentPrompts={sentPrompts}
        toolCallVisibility={chatPreferences.toolCallVisibility}
        announceLevel={chatPreferences.announceLevel}
        onSaveImage={imageActions.onSaveImage}
        onCopyImage={imageActions.onCopyImage}
        onOpenFile={onOpenFile}
        onOpenExternal={onOpenExternal}
        onSendMessage={() => {
          void submit();
          return false;
        }}
        draft={draft}
        onDraftChange={handleDraftChange}
        isRunning={stoppable !== null}
        activityState={stream.activityState}
        activityLabel={stream.activityLabel}
        onStopExecution={() => void stopTurn()}
        decisionCards={decisionItems}
        showHeader={!(mobile && selectedId === null && hideEmptyThreadHeader)}
        headerTitle={title}
        onBack={mobile && selectedId ? () => selectThread(null) : undefined}
        backTestId="chat-back-to-threads"
        backLabel="Back to threads"
        headerActions={workspaceHeaderActions}
        banner={workspaceBanner}
        emptyState={emptyState}
        streamHeader={streamHeader}
        streamFooter={streamFooter}
        streamTestId="chat-feed"
        streamRole="log"
        streamAriaLabel="Turn feed"
        composerToolbar={composerToolbar}
        composerPlaceholder={readOnly ? "Read-only view" : "Message Supervisor"}
        disabled={readOnly}
        showAttachments={true}
        onAttachFiles={(files) => stageFiles(files)}
        composerOffline={offline}
        composerStopping={stream.isStopping && stream.activeRequestId === stoppable}
        composerAttachDisabled={readOnly || !imagesAccepted || images.length >= MAX_TURN_IMAGES}
        composerAttachTitle={imagesAccepted ? "Attach images" : `${modelName} can't read images`}
        composerAttachAccept="image/png,image/jpeg,image/webp"
        composerLeftControls={composerLeftControls}
        harnessTrigger={composerModelTrigger}
        composerCardHeader={composerCardHeader}
        composerCardNotice={composerCardNotice}
        composerSubmitDisabled={(selectedId === null && newThreadDisabled) || (hasImages && !imagesAccepted)}
        composerSubmitting={sending}
        composerEmptyPrimaryAction={emptyPrimaryVoiceAction}
        composerInputTestId="chat-composer-input"
        composerSendTestId="chat-send"
        composerStopTestId="chat-stop"
        composerAttachTestId="chat-attach"
        composerFileInputTestId="chat-composer-file-input"
        dictationFence={threadKey}
        dictationSuspended={readOnly}
        className="flex-1"
      />
      {!mobile && composerMenu === "access" ? (
        <div
          ref={popoverRef}
          data-slot="popover-popup"
          data-native-terminal-yield="off"
          style={popoverStyle ?? POPOVER_FALLBACK.access}
          className="absolute z-40"
        >
          {accessMenuOptions}
        </div>
      ) : null}
      {!mobile && composerMenu === "model" && modelPickerElement ? (
        <div
          ref={popoverRef}
          data-slot="popover-popup"
          data-native-terminal-yield="off"
          style={popoverStyle ?? POPOVER_FALLBACK.model}
          className="absolute z-40"
        >
          {modelPickerElement}
        </div>
      ) : null}
      {!mobile && composerMenu === "effort" && efforts.length > 1 ? (
        <div
          ref={popoverRef}
          data-slot="popover-popup"
          data-native-terminal-yield="off"
          style={popoverStyle ?? POPOVER_FALLBACK.effort}
          className="absolute z-40"
        >
          {effortPickerElement}
        </div>
      ) : null}
    </div>
  );

  if (!mobile) {
    return (
      <ChatDensityProvider value="desktop">
        <section
          data-testid="supervisor-chat-surface"
          data-variant={variant}
          data-compact={compact ? "true" : undefined}
          aria-label="Supervisor chat"
          className={cn("flex h-full min-h-0 min-w-0 flex-1 text-[13px] text-chat-foreground", className)}
        >
          {compact ? null : (
            <aside
              data-testid="chat-thread-sidebar"
              aria-label="Chats"
              className="flex w-[264px] shrink-0 flex-col border-r border-chat-border bg-worktree-sidebar"
            >
              <div data-tauri-drag-region="true" className="shrink-0 pr-3 pt-2.5" style={{ paddingLeft: sidebarInsetPx + 12 + "px" }}>
                {sidebarHeader}
              </div>
              <div className="flex shrink-0 flex-col gap-2 px-3 pb-2 pt-3">
                {newThreadButton}
                {threadNotices}
              </div>
              <div className="min-h-0 flex-1 overflow-y-auto px-2 pb-3 scrollbar-sleek">{threadRows}</div>
            </aside>
          )}
          {main}
        </section>
      </ChatDensityProvider>
    );
  }

  return (
    <ChatDensityProvider value="mobile">
      <section
        data-testid="supervisor-chat-surface"
        data-variant={variant}
        aria-label="Supervisor chat"
        className={cn("flex h-full min-h-0 min-w-0 flex-col text-phone-body text-chat-foreground", className)}
      >
        {showList ? (
          <div data-testid="chat-thread-list-panel" className="flex min-w-0 flex-1 flex-col gap-3 overflow-y-auto px-5 pb-4 pt-2">
            <div className="flex items-center justify-between gap-2">
              <h3 className="text-phone-title font-semibold text-chat-foreground">Chats</h3>
              <div className="flex items-center gap-1.5">
                {memoryButton}
                {newThreadButton}
              </div>
            </div>
            {threadNotices}
            {threadRows}
          </div>
        ) : null}
        {showMain ? main : null}
        {/* The phone's sheets open outside the scrolling footer so they are never clipped. */}
        {memoryDrawer}
        {sheetHost ? createPortal(mobileComposerSheets, sheetHost) : mobileComposerSheets}
      </section>
    </ChatDensityProvider>
  );
}
