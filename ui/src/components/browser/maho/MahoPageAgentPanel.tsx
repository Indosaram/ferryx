import { LoaderCircle, Power, Send, Sparkles, Square, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type FormEvent, type KeyboardEvent } from "react";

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

export type PageAgentEntry = {
  id: string;
  prompt: string;
  status: "submitting" | "replied" | "error";
  summary: string;
  errorCode?: string;
  canEnableSupervisor?: boolean;
};

export type PageAgentConverseFn = (request: {
  text: string;
  mentions: string[];
  requestId: string;
}) => Promise<unknown>;

export function buildBrowserPageAgentInstruction(tab: BrowserStoreTab | null, prompt: string): string {
  const trimmed = prompt.trim();
  if (!tab) return trimmed;
  const title = tab.title.trim();
  const lines = [
    `[Browser page context: browserId=${tab.browserId}, url=${tab.url}${title ? `, title=${title}` : ""}]`,
    `Operate on this browser tab using Ferryx browser commands targeting --browser-id ${tab.browserId} (e.g. ferryx browser snapshot --browser-id ${tab.browserId}, click, fill, type, navigate, eval, console, errors) or the browser bridge tool.`,
    "",
    trimmed,
  ];
  return lines.join("\n");
}

function isSupervisorOffError(code: string | undefined, message: string): boolean {
  const upperCode = (code ?? "").toUpperCase();
  if (
    upperCode === "SUPERVISOR_OFFLINE"
    || upperCode === "SUPERVISOR_UNAVAILABLE"
    || upperCode === "ENGINE_UNAVAILABLE"
    || upperCode === "NOT_CONFIGURED"
    || upperCode === "HUB_UNAVAILABLE"
  ) {
    return true;
  }
  return /supervisor.*(off|stopped|not running|no supervisor identity|not enabled)|engine unavailable/i.test(message);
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

export type MahoPageAgentPanelProps = {
  tab: BrowserStoreTab | null;
  activity: BrowserAgentActivity;
  pendingPrompt?: { id: number; text: string } | null;
  onPendingPromptHandled?: () => void;
  onClose: () => void;
  converse?: PageAgentConverseFn;
  enableSupervisor?: () => Promise<void>;
};

export function MahoPageAgentPanel({
  tab,
  activity,
  pendingPrompt = null,
  onPendingPromptHandled,
  onClose,
  converse = converseSupervisor,
  enableSupervisor = defaultEnableSupervisor,
}: MahoPageAgentPanelProps) {
  const [draft, setDraft] = useState("");
  const [entries, setEntries] = useState<PageAgentEntry[]>([]);
  const [submitting, setSubmitting] = useState(false);
  const [enabling, setEnabling] = useState(false);
  const handledPromptIdRef = useRef<number | null>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  const isControlled = Boolean(tab && activity.controlledBrowserIds.includes(tab.browserId));
  const controllerLabel = tab ? activity.controllerLabelFor(tab.browserId) : null;
  const activeReceipt = tab ? activity.receiptFor(tab.browserId) : null;

  const submitPrompt = useCallback(
    async (rawPrompt: string) => {
      const prompt = rawPrompt.trim();
      if (!prompt || submitting) return;
      const entryId = newPageAgentRequestId();
      setEntries((current) => [
        ...current,
        { id: entryId, prompt, status: "submitting", summary: "Attaching agent to page…" },
      ]);
      setSubmitting(true);
      try {
        const instruction = buildBrowserPageAgentInstruction(tab, prompt);
        const value = await converse({
          text: instruction,
          mentions: [],
          requestId: entryId,
        });
        const reply = parseConverseReply(value);
        const summary = reply?.text?.trim() || "Agent received the page instruction.";
        setEntries((current) =>
          current.map((item) =>
            item.id === entryId
              ? { ...item, status: "replied", summary }
              : item,
          ),
        );
      } catch (error) {
        const errorCode = isStructuredIpcError(error) ? error.code : undefined;
        const message = extractIpcErrorMessage(error, "The agent did not receive that request.");
        setEntries((current) =>
          current.map((item) =>
            item.id === entryId
              ? {
                  ...item,
                  status: "error",
                  errorCode,
                  summary: message,
                  canEnableSupervisor: isSupervisorOffError(errorCode, message),
                }
              : item,
          ),
        );
      } finally {
        setSubmitting(false);
      }
    },
    [converse, submitting, tab],
  );

  const handleEnableAndRetry = useCallback(
    async (prompt: string) => {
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
      await submitPrompt(prompt);
    },
    [enableSupervisor, enabling, submitPrompt, submitting],
  );

  useEffect(() => {
    if (!pendingPrompt || handledPromptIdRef.current === pendingPrompt.id) return;
    handledPromptIdRef.current = pendingPrompt.id;
    onPendingPromptHandled?.();
    void submitPrompt(pendingPrompt.text);
  }, [onPendingPromptHandled, pendingPrompt, submitPrompt]);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const handleSubmit = (event: FormEvent) => {
    event.preventDefault();
    if (!draft.trim() || submitting) return;
    const text = draft;
    setDraft("");
    void submitPrompt(text);
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.nativeEvent.isComposing) return;
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      if (!draft.trim() || submitting) return;
      const text = draft;
      setDraft("");
      void submitPrompt(text);
    }
  };

  const hostLabel = tab ? displayHost(tab.url) : "No active page";

  return (
    <section
      data-testid="maho-page-agent-panel"
      aria-label="Page agent"
      className="flex h-full min-h-0 flex-col bg-card text-foreground"
    >
      <header className="flex shrink-0 items-center justify-between gap-2 border-b border-border px-3 py-2">
        <div className="flex min-w-0 items-center gap-1.5">
          <Sparkles className="size-3.5 shrink-0 text-primary" aria-hidden="true" />
          <span className="truncate text-xs font-semibold">Ask Agent</span>
        </div>
        <button
          type="button"
          aria-label="Close page agent"
          onClick={onClose}
          className="inline-flex size-6 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground"
        >
          <X className="size-3.5" aria-hidden="true" />
        </button>
      </header>

      <div className="shrink-0 border-b border-border/70 bg-muted/40 px-3 py-2 text-[11px]">
        <div className="flex items-center justify-between gap-2">
          <span className="truncate font-medium text-foreground" data-testid="maho-page-agent-context">
            {tab ? tab.title.trim() || hostLabel : "No active tab"}
          </span>
          {tab ? <span className="shrink-0 text-muted-foreground">{hostLabel}</span> : null}
        </div>
        {isControlled && tab ? (
          <div className="mt-1.5 flex items-center justify-between gap-2 text-primary">
            <span className="truncate">
              {controllerLabel ? `${controllerLabel} is operating on this page` : "Agent operating on this page"}
            </span>
            <button
              type="button"
              onClick={() => void activity.takeOver(tab.browserId)}
              className="inline-flex shrink-0 items-center gap-1 rounded border border-border bg-background px-1.5 py-0.5 text-[10px] font-medium text-foreground hover:bg-accent"
            >
              <Square className="size-2.5" aria-hidden="true" />
              Stop
            </button>
          </div>
        ) : null}
        {activeReceipt ? (
          <p className="mt-1 truncate text-[10px] text-muted-foreground">{activeReceipt}</p>
        ) : null}
      </div>

      <div className="flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto px-3 py-3 text-xs">
        {entries.length === 0 ? (
          <p className="text-muted-foreground">
            {tab
              ? "Tell the agent what to inspect, click, fill, or automate on this page."
              : "Open a page first, or ask the agent to open and act on a site."}
          </p>
        ) : (
          entries.map((entry) => (
            <div
              key={entry.id}
              data-testid="maho-page-agent-entry"
              data-status={entry.status}
              className="space-y-1.5 rounded-lg border border-border bg-background p-2.5"
            >
              <p className="font-medium text-foreground">{entry.prompt}</p>
              <p
                role={entry.status === "error" ? "alert" : "status"}
                className={
                  entry.status === "error"
                    ? "whitespace-pre-wrap text-[11px] text-destructive"
                    : "whitespace-pre-wrap text-[11px] text-muted-foreground"
                }
              >
                {entry.status === "submitting" ? (
                  <span className="inline-flex items-center gap-1">
                    <LoaderCircle className="size-3 animate-spin" aria-hidden="true" />
                    {entry.summary}
                  </span>
                ) : entry.errorCode ? (
                  `${entry.errorCode}: ${entry.summary}`
                ) : (
                  entry.summary
                )}
              </p>
              {entry.canEnableSupervisor ? (
                <button
                  type="button"
                  disabled={enabling || submitting}
                  onClick={() => void handleEnableAndRetry(entry.prompt)}
                  className="inline-flex items-center gap-1 rounded-md border border-border bg-card px-2 py-1 text-[11px] font-medium text-foreground hover:bg-accent disabled:opacity-50"
                >
                  <Power className="size-3" aria-hidden="true" />
                  {enabling ? "Starting supervisor…" : "Turn on Supervisor & retry"}
                </button>
              ) : null}
            </div>
          ))
        )}
      </div>

      <form onSubmit={handleSubmit} className="shrink-0 border-t border-border p-2.5">
        <div className="flex items-end gap-1.5 rounded-lg border border-border bg-background px-2.5 py-1.5 focus-within:ring-1 focus-within:ring-ring">
          <textarea
            ref={inputRef}
            rows={2}
            value={draft}
            disabled={submitting || enabling}
            onChange={(event) => setDraft(event.target.value)}
            onKeyDown={handleKeyDown}
            aria-label="Ask agent on this page"
            placeholder={tab ? `Ask agent on ${hostLabel}…` : "Ask agent…"}
            className="min-h-[36px] flex-1 resize-none bg-transparent text-xs text-foreground placeholder:text-muted-foreground focus:outline-none"
          />
          <button
            type="submit"
            disabled={!draft.trim() || submitting || enabling}
            aria-label="Send to page agent"
            className="inline-flex size-7 shrink-0 items-center justify-center rounded-md bg-primary text-primary-foreground hover:bg-primary/90 disabled:opacity-40"
          >
            <Send className="size-3.5" aria-hidden="true" />
          </button>
        </div>
      </form>
    </section>
  );
}
