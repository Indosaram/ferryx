import { Bot, ChevronDown, CircleAlert, LoaderCircle, Power, Send, Sparkles, Square, Unplug, X } from "lucide-react";
import {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent,
} from "react";

import {
  activeMentionQuery,
  applyMention,
  attachAgentToBrowserTab,
  attachableAgentOptions,
  browserAgentAttachHost,
  browserAgentAttachments,
  buildPageAgentInstruction,
  collectPageContexts,
  detachAgentFromBrowserTab,
  filterMentionCandidates,
  mentionToken,
  resolveMentions,
  useBrowserAgentAttachment,
  type AttachAgentRequest,
  type AttachAgentResult,
  type BrowserAgentAttachmentStore,
  type PageContextReader,
} from "../../../lib/browserAgentAttach";
import { getBrowserPageContext } from "../../../lib/browserAgent";
import { loadAgentSettings } from "../../../lib/agentsSettings";
import { extractIpcErrorMessage } from "../../../lib/sshHosts";
import { parseConverseReply } from "../../../lib/supervisorPanel/actions";
import {
  converseSupervisor,
  enableAgentControlOwner,
  isStructuredIpcError,
  startSupervisor,
} from "../../../lib/tauri";
import type { BrowserStoreTab } from "../../../state/browserStore";
import type { BrowserAgentActivity } from "./MahoAgentControl";
import { displayHost } from "./mahoBrowserTabActions";
import "./surfaces/agent.css";

const STARTER_PROMPTS = [
  "Summarize this page",
  "List key links",
  "Check form fields",
] as const;

export type PageAgentEntry = {
  id: string;
  prompt: string;
  status: "submitting" | "replied" | "error";
  summary: string;
  errorCode?: string;
  canEnableSupervisor?: boolean;
  /** Tabs mentioned with the prompt, so a retry or a spawn carries them too. */
  mentions?: BrowserStoreTab[];
};

/**
 * `mentions` are supervisor session refs (`host:session`), which a browser tab is not: tabs
 * mentioned with `@` travel as `tabMentions` (browser ids) and, with their context, in `text`.
 */
export type PageAgentConverseFn = (request: {
  text: string;
  mentions: string[];
  tabMentions?: string[];
  requestId: string;
}) => Promise<unknown>;

/** Kept for callers of the old name: the instruction without page context. */
export function buildBrowserPageAgentInstruction(tab: BrowserStoreTab | null, prompt: string): string {
  return buildPageAgentInstruction(tab, prompt);
}

function isSupervisorOffError(code: string | undefined): boolean {
  const upperCode = (code ?? "").toUpperCase();
  return (
    upperCode === "SUPERVISOR_OFFLINE"
    || upperCode === "SUPERVISOR_UNAVAILABLE"
    || upperCode === "ENGINE_UNAVAILABLE"
    || upperCode === "NOT_CONFIGURED"
    || upperCode === "HUB_UNAVAILABLE"
  );
}

function newPageAgentRequestId(): string {
  if (typeof globalThis.crypto?.randomUUID === "function") {
    return globalThis.crypto.randomUUID();
  }
  return `page-agent-${Date.now()}-${Math.random().toString(16).slice(2, 10)}`;
}

async function defaultEnableSupervisor(): Promise<void> {
  await enableAgentControlOwner();
  await startSupervisor();
}

const defaultConverse: PageAgentConverseFn = ({ text, mentions, requestId }) =>
  converseSupervisor({ text, mentions, requestId });

async function defaultAttach(request: AttachAgentRequest): Promise<AttachAgentResult> {
  const host = browserAgentAttachHost();
  if (!host) {
    return { ok: false, code: "UNSUPPORTED", message: "This window has no panes to open an agent in." };
  }
  return attachAgentToBrowserTab(request, host);
}

function readDefaultAgentId(): string | null {
  try {
    return loadAgentSettings().defaultAgentId;
  } catch {
    return null;
  }
}

export type MahoPageAgentPanelProps = {
  tab: BrowserStoreTab | null;
  activity: BrowserAgentActivity;
  /** Submitted as soon as it arrives (the command bar's ask mode). */
  pendingPrompt?: { id: number; text: string; mentions?: string[] } | null;
  onPendingPromptHandled?: () => void;
  /** Put in the composer without sending ("Ask agent about selection"). */
  prefill?: { id: number; text: string } | null;
  onPrefillHandled?: () => void;
  onClose: () => void;
  converse?: PageAgentConverseFn;
  enableSupervisor?: () => Promise<void>;
  /** Open tabs the `@` picker offers. */
  tabs?: readonly BrowserStoreTab[];
  readContext?: PageContextReader;
  attach?: (request: AttachAgentRequest) => Promise<AttachAgentResult>;
  detach?: (browserId: string) => Promise<unknown>;
  attachmentStore?: BrowserAgentAttachmentStore;
  defaultAgentId?: string | null;
};

export function MahoPageAgentPanel({
  tab,
  activity,
  pendingPrompt = null,
  onPendingPromptHandled,
  prefill = null,
  onPrefillHandled,
  onClose,
  converse = defaultConverse,
  enableSupervisor = defaultEnableSupervisor,
  tabs = [],
  readContext = getBrowserPageContext,
  attach = defaultAttach,
  detach,
  attachmentStore = browserAgentAttachments,
  defaultAgentId,
}: MahoPageAgentPanelProps) {
  const [draft, setDraft] = useState("");
  const [picked, setPicked] = useState<BrowserStoreTab[]>([]);
  const [entries, setEntries] = useState<PageAgentEntry[]>([]);
  const [submitting, setSubmitting] = useState(false);
  const [enabling, setEnabling] = useState(false);
  const [attaching, setAttaching] = useState(false);
  const [includePrivate, setIncludePrivate] = useState(false);
  const [mentionIndex, setMentionIndex] = useState(0);
  const [mentionDismissed, setMentionDismissed] = useState(false);
  const agentOptions = useMemo(
    () => attachableAgentOptions(defaultAgentId === undefined ? readDefaultAgentId() : defaultAgentId),
    [defaultAgentId],
  );
  const [agentId, setAgentId] = useState(() => agentOptions[0]!.id);
  const handledPromptIdRef = useRef<number | null>(null);
  const handledPrefillIdRef = useRef<number | null>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const listboxId = useId();
  const tabsById = useMemo(() => new Map(tabs.map((candidate) => [candidate.browserId, candidate])), [tabs]);

  const isControlled = Boolean(tab && activity.controlledBrowserIds.includes(tab.browserId));
  const controllerLabel = tab ? activity.controllerLabelFor(tab.browserId) : null;
  const activeReceipt = tab ? activity.receiptFor(tab.browserId) : null;
  const attachment = useBrowserAgentAttachment(tab?.browserId, attachmentStore);
  const isPrivate = Boolean(tab?.private);

  const mentionQuery = mentionDismissed ? null : activeMentionQuery(draft);
  const mentionCandidates = useMemo(
    () => (mentionQuery === null ? [] : filterMentionCandidates(tabs, mentionQuery, tab?.browserId)),
    [mentionQuery, tab?.browserId, tabs],
  );
  const pickerOpen = mentionQuery !== null && mentionCandidates.length > 0;
  const boundedMentionIndex = Math.min(mentionIndex, Math.max(0, mentionCandidates.length - 1));

  const pickMention = useCallback((candidate: BrowserStoreTab) => {
    setDraft((current) => applyMention(current, candidate));
    setPicked((current) => [...current, candidate]);
    setMentionIndex(0);
    inputRef.current?.focus();
  }, []);

  const updateEntry = (entryId: string, patch: Partial<PageAgentEntry>) => {
    setEntries((current) => current.map((item) => (item.id === entryId ? { ...item, ...patch } : item)));
  };

  const submitPrompt = useCallback(
    async (rawPrompt: string, mentions: BrowserStoreTab[]) => {
      const prompt = rawPrompt.trim();
      if (!prompt || submitting) return;
      const entryId = newPageAgentRequestId();
      setEntries((current) => [
        ...current,
        { id: entryId, prompt, status: "submitting", summary: "Reading the page…", mentions },
      ]);
      setSubmitting(true);
      try {
        const contexts = await collectPageContexts(tab, mentions, { includePrivateActive: includePrivate }, readContext);
        const instruction = buildPageAgentInstruction(tab, prompt, contexts);
        updateEntry(entryId, { summary: "Sending to the supervisor…" });
        const value = await converse({
          text: instruction,
          mentions: [],
          tabMentions: mentions.map((mention) => mention.browserId),
          requestId: entryId,
        });
        const reply = parseConverseReply(value);
        const summary = reply?.text?.trim() || "Agent received the page instruction.";
        updateEntry(entryId, { status: "replied", summary });
      } catch (error) {
        const errorCode = isStructuredIpcError(error) ? error.code : undefined;
        const message = extractIpcErrorMessage(error, "The agent did not receive that request.");
        updateEntry(entryId, {
          status: "error",
          errorCode,
          summary: message,
          canEnableSupervisor: isSupervisorOffError(errorCode),
        });
      } finally {
        setSubmitting(false);
      }
    },
    [converse, includePrivate, readContext, submitting, tab],
  );

  const attachNewAgent = useCallback(
    async (rawRequest: string, mentions: BrowserStoreTab[]) => {
      if (!tab || attaching) return;
      const entryId = newPageAgentRequestId();
      const label = agentOptions.find((option) => option.id === agentId)?.label ?? agentId;
      setEntries((current) => [
        ...current,
        {
          id: entryId,
          prompt: rawRequest.trim() || `Attach ${label}`,
          status: "submitting",
          summary: `Starting ${label} beside this tab…`,
          mentions,
        },
      ]);
      setAttaching(true);
      try {
        const result = await attach({
          tab,
          agent: agentId,
          request: rawRequest,
          mentions,
          includePrivateActive: includePrivate,
        });
        if (result.ok) {
          const attached = result.origin
            ? `${result.attachment.label} is attached to this tab. Approve its access to ${result.origin} when asked.`
            : `${result.attachment.label} is attached to this tab.`;
          updateEntry(entryId, {
            status: "replied",
            summary: result.placed ? attached : `${attached} No pane could be opened beside the browser; find it in the agents list.`,
          });
        } else {
          updateEntry(entryId, { status: "error", errorCode: result.code, summary: result.message });
        }
      } finally {
        setAttaching(false);
      }
    },
    [agentId, agentOptions, attach, attaching, includePrivate, tab],
  );

  const handleEnableAndRetry = useCallback(
    async (entry: PageAgentEntry) => {
      if (enabling || submitting) return;
      setEnabling(true);
      try {
        await enableSupervisor();
      } catch (error) {
        const errorCode = isStructuredIpcError(error) ? error.code : undefined;
        const message = extractIpcErrorMessage(error, "Could not turn on the supervisor.");
        setEntries((current) => [
          ...current,
          {
            id: newPageAgentRequestId(),
            prompt: "Turn on Supervisor",
            status: "error",
            errorCode,
            summary: message,
          },
        ]);
        setEnabling(false);
        return;
      }
      setEnabling(false);
      await submitPrompt(entry.prompt, entry.mentions ?? []);
    },
    [enableSupervisor, enabling, submitPrompt, submitting],
  );

  const handleDetach = useCallback(async () => {
    if (!tab) return;
    const result = detach
      ? await detach(tab.browserId)
      : await detachAgentFromBrowserTab(tab.browserId, { store: attachmentStore });
    if (result && typeof result === "object" && (result as { ok?: boolean }).ok === false) {
      const failure = result as { code: string; message: string };
      setEntries((current) => [
        ...current,
        { id: newPageAgentRequestId(), prompt: "Detach agent", status: "error", errorCode: failure.code, summary: failure.message },
      ]);
    }
  }, [attachmentStore, detach, tab]);

  useEffect(() => {
    if (!pendingPrompt || handledPromptIdRef.current === pendingPrompt.id) return;
    handledPromptIdRef.current = pendingPrompt.id;
    onPendingPromptHandled?.();
    const mentions = (pendingPrompt.mentions ?? [])
      .map((browserId) => tabsById.get(browserId))
      .filter((candidate): candidate is BrowserStoreTab => Boolean(candidate));
    void submitPrompt(pendingPrompt.text, mentions);
  }, [onPendingPromptHandled, pendingPrompt, submitPrompt, tabsById]);

  useEffect(() => {
    if (!prefill || handledPrefillIdRef.current === prefill.id) return;
    handledPrefillIdRef.current = prefill.id;
    onPrefillHandled?.();
    setDraft(prefill.text);
    inputRef.current?.focus();
  }, [onPrefillHandled, prefill]);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const takeDraft = (): { text: string; mentions: BrowserStoreTab[] } | null => {
    if (!draft.trim() || submitting) return null;
    const text = draft;
    const mentions = resolveMentions(text, picked);
    setDraft("");
    setPicked([]);
    return { text, mentions };
  };

  const handleSubmit = (event: FormEvent) => {
    event.preventDefault();
    const taken = takeDraft();
    if (taken) void submitPrompt(taken.text, taken.mentions);
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.nativeEvent.isComposing) return;
    if (pickerOpen) {
      if (event.key === "ArrowDown" || event.key === "ArrowUp") {
        event.preventDefault();
        const step = event.key === "ArrowDown" ? 1 : -1;
        setMentionIndex((current) => (current + step + mentionCandidates.length) % mentionCandidates.length);
        return;
      }
      if (event.key === "Enter" || event.key === "Tab") {
        event.preventDefault();
        const candidate = mentionCandidates[boundedMentionIndex];
        if (candidate) pickMention(candidate);
        return;
      }
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        setMentionDismissed(true);
        return;
      }
    }
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      const taken = takeDraft();
      if (taken) void submitPrompt(taken.text, taken.mentions);
    }
  };

  const handleAttachClick = () => {
    const mentions = resolveMentions(draft, picked);
    const request = draft;
    setDraft("");
    setPicked([]);
    void attachNewAgent(request, mentions);
  };

  const handleSuggestionClick = (suggestion: string) => {
    setDraft(suggestion);
    setMentionDismissed(true);
    inputRef.current?.focus();
  };

  const hostLabel = tab ? displayHost(tab.url) : "No active page";
  const busy = submitting || enabling || attaching;

  return (
    <section
      data-testid="maho-page-agent-panel"
      aria-label="Page agent"
      className="maho-page-agent"
    >
      <header className="maho-page-agent__header">
        <div className="maho-page-agent__brand">
          <span className="maho-page-agent__brand-icon" aria-hidden="true">
            <Sparkles className="size-3.5" />
          </span>
          <h2 className="maho-page-agent__title">Ask Agent</h2>
        </div>
        <button
          type="button"
          aria-label="Close page agent"
          onClick={onClose}
          className="maho-page-agent__close"
        >
          <X className="size-3.5" aria-hidden="true" />
        </button>
      </header>

      <div className="maho-page-agent__context-wrap">
        <div className="maho-page-agent__context-card">
          <div className="maho-page-agent__page-row">
            <span className="maho-page-agent__page-title" data-testid="maho-page-agent-context">
              {tab ? tab.title.trim() || hostLabel : "No active tab"}
            </span>
            {tab ? <span className="maho-page-agent__host-pill">{hostLabel}</span> : null}
          </div>
          {isControlled && tab ? (
            <div className="maho-page-agent__status-bar">
              <span className="maho-page-agent__status-label">
                <span className="maho-page-agent__status-dot" aria-hidden="true" />
                <span className="maho-page-agent__status-text">
                  {controllerLabel ? `${controllerLabel} is operating on this page` : "Agent operating on this page"}
                </span>
              </span>
              <button
                type="button"
                onClick={() => void activity.takeOver(tab.browserId)}
                className="maho-page-agent__chip-btn"
              >
                <Square className="size-2.5" aria-hidden="true" />
                Stop
              </button>
            </div>
          ) : null}
          {attachment ? (
            <div
              data-testid="maho-page-agent-attached"
              className="maho-page-agent__attached-bar"
            >
              <span className="maho-page-agent__attached-label">
                <Bot className="maho-page-agent__attached-icon" aria-hidden="true" />
                {`${attachment.label} attached`}
              </span>
              <button
                type="button"
                onClick={() => void handleDetach()}
                title="Revoke its access to this tab; the agent keeps running"
                className="maho-page-agent__chip-btn"
              >
                <Unplug className="size-2.5" aria-hidden="true" />
                Detach
              </button>
            </div>
          ) : null}
          {activeReceipt ? (
            <p className="maho-page-agent__receipt" title={activeReceipt}>{activeReceipt}</p>
          ) : null}
          {tab && isPrivate ? (
            <label className="maho-page-agent__private-opt">
              <input
                type="checkbox"
                checked={includePrivate}
                onChange={(event) => setIncludePrivate(event.target.checked)}
              />
              Include this private page's text
            </label>
          ) : null}
          {tab ? (
            <div className="maho-page-agent__attach-controls">
              <div className="maho-page-agent__select-wrap">
                <select
                  aria-label="Agent to attach"
                  value={agentId}
                  onChange={(event) => setAgentId(event.target.value)}
                  className="maho-page-agent__select"
                >
                  {agentOptions.map((option) => (
                    <option key={option.id} value={option.id}>
                      {option.label}
                    </option>
                  ))}
                </select>
                <ChevronDown
                  className="maho-page-agent__select-chevron pointer-events-none size-3.5 text-muted-foreground"
                  aria-hidden="true"
                />
              </div>
              <button
                type="button"
                disabled={busy}
                onClick={handleAttachClick}
                className="maho-page-agent__attach-btn"
              >
                <Bot className="size-3.5" aria-hidden="true" />
                Attach agent to this tab
              </button>
            </div>
          ) : null}
        </div>
      </div>

      <div className="maho-page-agent__body scrollbar-sleek">
        {entries.length === 0 ? (
          <div className="maho-page-agent__empty">
            <span className="maho-page-agent__empty-badge" aria-hidden="true">
              <Sparkles className="size-4" />
            </span>
            <p className="maho-page-agent__empty-title">
              {tab ? "Ask about this page" : "No active page"}
            </p>
            <p className="maho-page-agent__empty-copy">
              {tab
                ? "Tell the agent what to inspect, click, fill, or automate on this page. Type @ to mention another tab."
                : "Open a page first, or ask the agent to open and act on a site."}
            </p>
            {tab ? (
              <div className="maho-page-agent__suggestions">
                {STARTER_PROMPTS.map((prompt) => (
                  <button
                    key={prompt}
                    type="button"
                    disabled={busy}
                    onClick={() => handleSuggestionClick(prompt)}
                    className="maho-page-agent__suggestion maho-page-agent__starter"
                  >
                    {prompt}
                  </button>
                ))}
              </div>
            ) : null}
          </div>
        ) : (
          entries.map((entry) => (
            <div
              key={entry.id}
              data-testid="maho-page-agent-entry"
              data-status={entry.status}
              className="maho-page-agent__entry"
            >
              <div className="maho-page-agent__entry-header">
                <p className="maho-page-agent__entry-prompt">{entry.prompt}</p>
                {entry.mentions && entry.mentions.length > 0 ? (
                  <p className="maho-page-agent__entry-mentions" data-testid="maho-page-agent-entry-mentions">
                    {`With ${entry.mentions.map((mention) => mentionToken(mention)).join(", ")}`}
                  </p>
                ) : null}
              </div>
              <div className="maho-page-agent__entry-response">
                <div className="maho-page-agent__entry-reply">
                  <span
                    className="maho-page-agent__entry-status-icon"
                    data-status={entry.status}
                    aria-hidden="true"
                  >
                    {entry.status === "submitting" ? (
                      <LoaderCircle className="size-3 animate-spin" />
                    ) : entry.status === "error" ? (
                      <CircleAlert className="size-3" />
                    ) : (
                      <span className="maho-page-agent__entry-status-dot" />
                    )}
                  </span>
                  <p
                    role={entry.status === "error" ? "alert" : "status"}
                    className={
                      entry.status === "error"
                        ? "maho-page-agent__entry-summary maho-page-agent__entry-summary--error"
                        : entry.status === "submitting"
                          ? "maho-page-agent__entry-summary maho-page-agent__entry-summary--submitting"
                          : "maho-page-agent__entry-summary"
                    }
                  >
                    {entry.errorCode ? `${entry.errorCode}: ${entry.summary}` : entry.summary}
                  </p>
                </div>
                {entry.canEnableSupervisor ? (
                  <div className="maho-page-agent__recovery">
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => void handleEnableAndRetry(entry)}
                      className="maho-page-agent__recovery-btn maho-page-agent__recovery-btn--primary"
                    >
                      <Power className="size-3" aria-hidden="true" />
                      {enabling ? "Starting supervisor…" : "Turn on Supervisor & retry"}
                    </button>
                    {tab ? (
                      <button
                        type="button"
                        disabled={busy}
                        onClick={() => void attachNewAgent(entry.prompt, entry.mentions ?? [])}
                        className="maho-page-agent__recovery-btn"
                      >
                        <Bot className="size-3" aria-hidden="true" />
                        Spawn a new agent
                      </button>
                    ) : null}
                  </div>
                ) : null}
              </div>
            </div>
          ))
        )}
      </div>

      <form onSubmit={handleSubmit} className="maho-page-agent__composer-form">
        {pickerOpen ? (
          <ul
            id={listboxId}
            role="listbox"
            aria-label="Mention a tab"
            className="maho-page-agent__mentions"
          >
            {mentionCandidates.map((candidate, index) => (
              <li
                key={candidate.browserId}
                role="option"
                aria-selected={index === boundedMentionIndex}
                data-browser-id={candidate.browserId}
                onMouseDown={(event) => {
                  event.preventDefault();
                  pickMention(candidate);
                }}
                className="maho-page-agent__mention-item"
              >
                <span className="maho-page-agent__mention-title">{candidate.title.trim() || displayHost(candidate.url)}</span>
                <span className="maho-page-agent__mention-host">{displayHost(candidate.url)}</span>
              </li>
            ))}
          </ul>
        ) : null}
        <div className="maho-page-agent__composer">
          <textarea
            ref={inputRef}
            rows={2}
            value={draft}
            disabled={busy}
            onChange={(event) => {
              setDraft(event.target.value);
              setMentionDismissed(false);
              setMentionIndex(0);
            }}
            onKeyDown={handleKeyDown}
            aria-label="Ask agent on this page"
            aria-controls={pickerOpen ? listboxId : undefined}
            aria-expanded={pickerOpen}
            placeholder={tab ? `Ask agent on ${hostLabel}…` : "Ask agent…"}
            className="maho-page-agent__input"
          />
          <button
            type="submit"
            disabled={!draft.trim() || busy}
            aria-label="Send to page agent"
            className="maho-page-agent__send"
          >
            <Send className="size-3.5" aria-hidden="true" />
          </button>
        </div>
      </form>
    </section>
  );
}
