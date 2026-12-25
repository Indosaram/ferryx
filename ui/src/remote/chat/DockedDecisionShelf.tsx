import React, { createContext, useContext, useEffect, useRef, useState } from "react";
import { ChevronLeft, ChevronRight } from "lucide-react";
import { cn } from "../../lib/cn";
import { chatDensityClasses, useChatDensity } from "./ChatDensityContext";
import { isImeConfirmingKey } from "./imeKeys";

/**
 * Can a key pressed anywhere on the page be read as this card's? Only while the card is in
 * the pane the user is looking at: panes stay mounted while hidden (`DesktopChatPane`'s
 * `hidden={!visible}`, `TerminalSplitView`'s `hidden` tab containers), and a card in a
 * background pane must not take the digit the user meant for the visible one (t3code:
 * `!isCollapsed && !backgroundThread`).
 */
function cardIsOnScreen(card: HTMLElement | null): boolean {
  if (card === null || card.closest('[hidden], [inert], [aria-hidden="true"]') !== null) {
    return false;
  }
  const view = card.ownerDocument.defaultView;
  if (view === null) return true;
  // `hidden` as a class (`display: none`) and `invisible` (`visibility: hidden`) leave no
  // ancestor attribute to look for, so ask what the browser actually lays out.
  for (let node: HTMLElement | null = card; node !== null; node = node.parentElement) {
    const style = view.getComputedStyle(node);
    if (style.display === "none" || style.visibility === "hidden") return false;
  }
  return true;
}

/**
 * The option a digit key picks on a decision card, or null when the key is not the card's: a
 * modifier chord, an IME-confirming key, a digit typed into any text field (the composer, an
 * answer input, an editor), a key inside a popup or dialog, or a card the user cannot see.
 */
export function decisionShortcutIndex(event: KeyboardEvent, card: HTMLElement | null): number | null {
  if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return null;
  if (isImeConfirmingKey(event as unknown as React.KeyboardEvent, false)) return null;
  const digit = Number.parseInt(event.key, 10);
  if (Number.isNaN(digit) || digit < 1 || digit > 9) return null;
  const target = event.target;
  if (
    target instanceof HTMLInputElement ||
    target instanceof HTMLTextAreaElement ||
    target instanceof HTMLSelectElement
  ) {
    return null;
  }
  if (
    target instanceof HTMLElement &&
    target.closest(
      '[contenteditable]:not([contenteditable="false"]), [role="dialog"], [aria-modal="true"], [role="menu"], [role="combobox"], [data-slot$="popup"]',
    )
  ) {
    return null;
  }
  if (!cardIsOnScreen(card)) return null;
  return digit - 1;
}

export type ApprovalAction = "accept" | "decline" | "cancel";

export interface ApprovalDecisionData {
  readonly description?: string;
  readonly onAction: (action: ApprovalAction) => void;
  readonly disabled?: boolean;
}

export interface QuestionOption {
  readonly id: string;
  readonly label: string;
  readonly description?: string;
}

export interface QuestionDecisionData {
  readonly prompt?: string;
  readonly options?: readonly QuestionOption[];
  readonly allowText?: boolean;
  readonly secret?: boolean;
  readonly placeholder?: string;
  readonly onSelectOption?: (optionId: string) => void;
  readonly onSubmitText?: (value: string) => void;
  readonly disabled?: boolean;
}

export type GoalContractAction = "approve" | "accept-revision" | "reject-revision";

export interface GoalContractDecisionData {
  readonly summary?: string;
  readonly criteria?: readonly string[];
  readonly isRevision?: boolean;
  readonly revisionNote?: string;
  readonly onAction: (action: GoalContractAction) => void;
  readonly disabled?: boolean;
}

export interface DecisionShelfItem {
  readonly id: string;
  /** Names the decision in the shelf header, e.g. "Allow command?". */
  readonly label: string;
  readonly tone?: "danger" | "warning";
  readonly kind?: "approval" | "question" | "goal_contract";
  readonly approval?: ApprovalDecisionData;
  readonly question?: QuestionDecisionData;
  readonly goalContract?: GoalContractDecisionData;
  readonly content?: React.ReactNode;
}

export function createApprovalShelfItem(
  id: string,
  label: string,
  approval: ApprovalDecisionData,
  tone: "danger" | "warning" = "warning",
): DecisionShelfItem {
  return { id, label, tone, kind: "approval", approval };
}

export function createQuestionShelfItem(
  id: string,
  label: string,
  question: QuestionDecisionData,
  tone: "danger" | "warning" = "warning",
): DecisionShelfItem {
  return { id, label, tone, kind: "question", question };
}

export function createGoalContractShelfItem(
  id: string,
  label: string,
  goalContract: GoalContractDecisionData,
  tone: "danger" | "warning" = "warning",
): DecisionShelfItem {
  return { id, label, tone, kind: "goal_contract", goalContract };
}

const InDecisionShelf = createContext(false);

/** A decision card drawn inside the shelf drops its own tray: the shelf is the tray. */
export function useDecisionCardChrome(): string | null {
  return useContext(InDecisionShelf) ? "my-0 rounded-none border-0 bg-transparent shadow-none" : null;
}

const FOCUSABLE_OPTION =
  '[role="radio"]:not([disabled]), [role="option"]:not([disabled]), [role="checkbox"]:not([disabled]), button:not([disabled])';

const ACTION_BUTTON_BASE =
  "inline-flex items-center justify-center gap-1.5 rounded-lg font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";

function ApprovalDecisionBody({ data }: { data: ApprovalDecisionData }) {
  const dc = chatDensityClasses(useChatDensity());
  const actionClass = cn(ACTION_BUTTON_BASE, dc.decisionAction);
  return (
    <div data-testid="decision-approval-card" className="flex flex-col gap-2.5 p-3.5">
      {data.description ? (
        <p className="text-[13px] text-chat-foreground-secondary">{data.description}</p>
      ) : null}
      <div className="flex flex-wrap items-center gap-2">
        <button
          type="button"
          data-testid="decision-approval-accept"
          disabled={data.disabled}
          onClick={() => data.onAction("accept")}
          className={cn(actionClass, "bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90")}
        >
          <span className="font-mono text-xs opacity-80">1</span>
          Accept
        </button>
        <button
          type="button"
          data-testid="decision-approval-decline"
          disabled={data.disabled}
          onClick={() => data.onAction("decline")}
          className={cn(actionClass, "border border-chat-border bg-chat-surface text-chat-danger hover:bg-chat-surface-hover")}
        >
          <span className="font-mono text-xs opacity-80">2</span>
          Decline
        </button>
        <button
          type="button"
          data-testid="decision-approval-cancel"
          disabled={data.disabled}
          onClick={() => data.onAction("cancel")}
          className={cn(actionClass, "border border-chat-border bg-transparent text-chat-foreground-secondary hover:bg-chat-surface-hover hover:text-chat-foreground")}
        >
          <span className="font-mono text-xs opacity-80">3</span>
          Cancel
        </button>
      </div>
    </div>
  );
}

function QuestionDecisionBody({ data }: { data: QuestionDecisionData }) {
  const dc = chatDensityClasses(useChatDensity());
  const actionClass = cn(ACTION_BUTTON_BASE, dc.decisionAction);
  const [answer, setAnswer] = useState("");
  const showInput = Boolean(data.allowText || data.secret || !data.options || data.options.length === 0);

  const submit = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const trimmed = answer.trim();
    if (!trimmed || !data.onSubmitText || data.disabled) return;
    data.onSubmitText(trimmed);
    setAnswer("");
  };

  return (
    <div data-testid="decision-question-card" className="flex flex-col gap-2.5 p-3.5">
      {data.prompt ? <p className="text-[13px] text-chat-foreground">{data.prompt}</p> : null}
      {data.options && data.options.length > 0 ? (
        <div role="group" aria-label="Answer options" className="flex flex-wrap gap-2">
          {data.options.map((option, idx) => (
            <button
              key={option.id}
              type="button"
              data-testid={`decision-question-option-${option.id}`}
              disabled={data.disabled}
              onClick={() => data.onSelectOption?.(option.id)}
              className={cn(
                actionClass,
                "border border-chat-border bg-chat-surface text-chat-foreground hover:bg-chat-surface-hover",
              )}
            >
              {idx < 9 ? <span className="font-mono text-xs text-chat-foreground-tertiary">{idx + 1}</span> : null}
              <span>{option.label}</span>
            </button>
          ))}
        </div>
      ) : null}
      {showInput && data.onSubmitText ? (
        <form onSubmit={submit} className="flex items-center gap-2">
          <input
            type={data.secret ? "password" : "text"}
            data-testid="decision-question-input"
            value={answer}
            disabled={data.disabled}
            autoComplete={data.secret ? "off" : undefined}
            placeholder={data.placeholder ?? (data.secret ? "Enter secret value" : "Type your answer")}
            onChange={(event) => setAnswer(event.target.value)}
            className={cn(
              "min-w-0 flex-1 rounded-lg border border-chat-composer-border bg-chat-surface px-3 text-chat-foreground placeholder:text-chat-foreground-tertiary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              dc.optionInput,
            )}
          />
          <button
            type="submit"
            data-testid="decision-question-submit"
            disabled={data.disabled || answer.trim().length === 0}
            className={cn(actionClass, "bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90")}
          >
            Submit
          </button>
        </form>
      ) : null}
    </div>
  );
}

function GoalContractDecisionBody({ data }: { data: GoalContractDecisionData }) {
  const dc = chatDensityClasses(useChatDensity());
  const actionClass = cn(ACTION_BUTTON_BASE, dc.decisionAction);
  const revision = Boolean(data.isRevision);
  return (
    <div data-testid="decision-goal-contract-card" className="flex flex-col gap-2.5 p-3.5">
      {data.summary ? <p className="text-[13px] font-medium text-chat-foreground">{data.summary}</p> : null}
      {data.revisionNote ? (
        <p data-testid="decision-goal-revision-note" className="text-[13px] text-chat-foreground-secondary">
          {data.revisionNote}
        </p>
      ) : null}
      {data.criteria && data.criteria.length > 0 ? (
        <ul className="list-disc space-y-0.5 pl-5 text-[13px] text-chat-foreground-secondary">
          {data.criteria.map((criterion) => (
            <li key={criterion}>{criterion}</li>
          ))}
        </ul>
      ) : null}
      <div className="flex flex-wrap items-center gap-2">
        {revision ? (
          <>
            <button
              type="button"
              data-testid="decision-goal-accept-revision"
              disabled={data.disabled}
              onClick={() => data.onAction("accept-revision")}
              className={cn(actionClass, "bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90")}
            >
              <span className="font-mono text-xs opacity-80">1</span>
              Accept revision
            </button>
            <button
              type="button"
              data-testid="decision-goal-reject-revision"
              disabled={data.disabled}
              onClick={() => data.onAction("reject-revision")}
              className={cn(actionClass, "border border-chat-border bg-chat-surface text-chat-danger hover:bg-chat-surface-hover")}
            >
              <span className="font-mono text-xs opacity-80">2</span>
              Reject revision
            </button>
          </>
        ) : (
          <>
            <button
              type="button"
              data-testid="decision-goal-approve"
              disabled={data.disabled}
              onClick={() => data.onAction("approve")}
              className={cn(actionClass, "bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90")}
            >
              <span className="font-mono text-xs opacity-80">1</span>
              Approve contract
            </button>
            <button
              type="button"
              data-testid="decision-goal-reject-revision"
              disabled={data.disabled}
              onClick={() => data.onAction("reject-revision")}
              className={cn(actionClass, "border border-chat-border bg-chat-surface text-chat-danger hover:bg-chat-surface-hover")}
            >
              <span className="font-mono text-xs opacity-80">2</span>
              Reject revision
            </button>
          </>
        )}
      </div>
    </div>
  );
}

function renderShelfContent(item: DecisionShelfItem): React.ReactNode {
  if (item.approval) return <ApprovalDecisionBody data={item.approval} />;
  if (item.question) return <QuestionDecisionBody data={item.question} />;
  if (item.goalContract) return <GoalContractDecisionBody data={item.goalContract} />;
  return item.content ?? null;
}

/**
 * The one place a pending decision is drawn: docked directly above the message box, one at a
 * time with a "1 of N" pager. `Esc` or Later folds it to a single line so the transcript stays
 * readable; a decision the shelf has not shown before unfolds it again.
 */
export function DockedDecisionShelf({ items, className }: { items: readonly DecisionShelfItem[]; className?: string }) {
  const dc = chatDensityClasses(useChatDensity());
  const [index, setIndex] = useState(0);
  const [folded, setFolded] = useState(false);
  const seen = useRef<Set<string>>(new Set());
  const shelfRef = useRef<HTMLElement | null>(null);
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const showRef = useRef<HTMLButtonElement | null>(null);

  const ids = items.map((item) => item.id).join("\u0000");
  useEffect(() => {
    let fresh: number | null = null;
    items.forEach((item, at) => {
      if (!seen.current.has(item.id)) {
        seen.current.add(item.id);
        if (fresh === null) fresh = at;
      }
    });
    if (fresh !== null) {
      setFolded(false);
      setIndex(fresh);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- keyed on the id list
  }, [ids]);

  // Focus follows the fold only when the user moved it: Later or Esc lands on Show, Show lands on
  // the first option. A fold the shelf made itself never pulls focus out of the composer.
  const moveFocus = useRef(false);
  useEffect(() => {
    if (!moveFocus.current) return;
    moveFocus.current = false;
    if (folded) showRef.current?.focus();
    else bodyRef.current?.querySelector<HTMLElement>(FOCUSABLE_OPTION)?.focus();
  }, [folded]);

  const current = items.length > 0 ? items[Math.min(index, items.length - 1)]! : null;

  // Digit shortcuts (1–9) act on structured decisions only when focus is outside inputs/composers
  // and IME composition is not active (guarded by decisionShortcutIndex).
  useEffect(() => {
    if (folded || !current) return;
    if (!current.approval && !current.question && !current.goalContract) return;
    const onKeyDown = (event: KeyboardEvent) => {
      const picked = decisionShortcutIndex(event, shelfRef.current);
      if (picked === null) return;
      if (current.approval && !current.approval.disabled) {
        const actions: ApprovalAction[] = ["accept", "decline", "cancel"];
        const action = actions[picked];
        if (action) {
          event.preventDefault();
          current.approval.onAction(action);
        }
        return;
      }
      if (current.question && !current.question.disabled && current.question.options) {
        const option = current.question.options[picked];
        if (option) {
          event.preventDefault();
          current.question.onSelectOption?.(option.id);
        }
        return;
      }
      if (current.goalContract && !current.goalContract.disabled) {
        const primary: GoalContractAction = current.goalContract.isRevision ? "accept-revision" : "approve";
        const actions: GoalContractAction[] = [primary, "reject-revision"];
        const action = actions[picked];
        if (action) {
          event.preventDefault();
          current.goalContract.onAction(action);
        }
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [current, folded]);

  if (!current) return null;
  const at = Math.min(index, items.length - 1);
  const count = items.length;
  const tray = cn(
    "mx-auto mb-2 w-full overflow-hidden rounded-2xl border border-chat-border bg-chat-surface-raised shadow-sm",
    dc.columnWidth,
  );
  const dot = (
    <span
      aria-hidden="true"
      className={cn("size-1.5 shrink-0 rounded-full", current.tone === "danger" ? "bg-chat-danger" : "bg-status-warning")}
    />
  );

  if (folded) {
    return (
      <div data-testid="decision-shelf" data-folded="" className={cn(tray, className)}>
        <div
          data-testid="decision-shelf-folded"
          className={cn("flex items-center gap-2 text-chat-foreground-secondary", dc.decisionShelfHeader)}
        >
          {dot}
          <span className="min-w-0 flex-1 truncate">
            {count} {count === 1 ? "decision" : "decisions"} waiting
          </span>
          <button
            ref={showRef}
            type="button"
            data-testid="decision-shelf-show"
            onClick={() => {
              moveFocus.current = true;
              setFolded(false);
            }}
            className={cn(
              "flex items-center rounded-full px-3.5 font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              dc.decisionShelfAction,
            )}
          >
            Show
          </button>
        </div>
      </div>
    );
  }

  const fold = () => {
    moveFocus.current = true;
    setFolded(true);
  };

  return (
    <section
      ref={shelfRef}
      data-testid="decision-shelf"
      data-decision-kind={current.kind ?? "custom"}
      aria-label="Decisions waiting"
      className={cn(tray, className)}
      onKeyDown={(event) => {
        if (event.key === "Escape" && !event.defaultPrevented) {
          event.preventDefault();
          fold();
          return;
        }
        const editable =
          event.target instanceof HTMLInputElement || event.target instanceof HTMLTextAreaElement;
        if (editable || count < 2) return;
        if (event.key === "ArrowLeft") setIndex((value) => (value - 1 + count) % count);
        if (event.key === "ArrowRight") setIndex((value) => (value + 1) % count);
      }}
    >
      <header className={cn("flex items-center gap-2 border-b border-chat-border", dc.decisionShelfHeader)}>
        {dot}
        <span data-testid="decision-shelf-label" className="min-w-0 flex-1 truncate font-medium text-chat-foreground-secondary">
          {current.label}
        </span>
        {count > 1 && (
          <span className="flex items-center gap-0.5 text-chat-foreground-tertiary">
            <button
              type="button"
              data-testid="decision-shelf-prev"
              aria-label="Previous decision"
              aria-keyshortcuts="ArrowLeft"
              onClick={() => setIndex((at - 1 + count) % count)}
              className={cn(
                "flex items-center justify-center rounded-md transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                dc.decisionShelfPagerButton,
              )}
            >
              <ChevronLeft aria-hidden="true" className="size-3.5" />
            </button>
            <span data-testid="decision-shelf-pager" className="font-mono text-xs tabular-nums">
              {at + 1} of {count}
            </span>
            <button
              type="button"
              data-testid="decision-shelf-next"
              aria-label="Next decision"
              aria-keyshortcuts="ArrowRight"
              onClick={() => setIndex((at + 1) % count)}
              className={cn(
                "flex items-center justify-center rounded-md transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                dc.decisionShelfPagerButton,
              )}
            >
              <ChevronRight aria-hidden="true" className="size-3.5" />
            </button>
          </span>
        )}
        <button
          type="button"
          data-testid="decision-shelf-later"
          aria-keyshortcuts="Escape"
          onClick={fold}
          className={cn(
            "flex items-center rounded-full px-3 text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            dc.decisionShelfAction,
          )}
        >
          Later
        </button>
      </header>
      <div ref={bodyRef} key={current.id} data-testid="decision-shelf-body" className="max-h-[50vh] overflow-y-auto scrollbar-sleek">
        <InDecisionShelf.Provider value={true}>{renderShelfContent(current)}</InDecisionShelf.Provider>
      </div>
    </section>
  );
}
