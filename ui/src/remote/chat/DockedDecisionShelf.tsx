import React, { createContext, useContext, useEffect, useRef, useState } from "react";
import { ChevronLeft, ChevronRight } from "lucide-react";
import { cn } from "../../lib/cn";
import { useStablePick } from "../../lib/useStablePick";
import { chatDensityClasses, useChatDensity } from "./ChatDensityContext";
import { isImeConfirmingKey } from "./imeKeys";
import { CHAT_COPY } from "./chatCopy";

import { tr } from "../../mail/app/i18n/language";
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

export interface DecisionShelfItem {
  readonly id: string;
  /** Names the decision in the shelf header, e.g. "Allow command?". */
  readonly label: string;
  readonly tone?: "danger" | "warning";
  readonly kind?: "approval" | "question" | "goal_contract";
  readonly content: React.ReactNode;
}

const InDecisionShelf = createContext(false);

/** A decision card drawn inside the shelf drops its own tray: the shelf is the tray. */
export function useDecisionCardChrome(): string | null {
  return useContext(InDecisionShelf) ? "my-0 rounded-none border-0 bg-transparent shadow-none" : null;
}

const FOCUSABLE_OPTION =
  '[role="radio"]:not([disabled]), [role="option"]:not([disabled]), [role="checkbox"]:not([disabled]), button:not([disabled])';

/**
 * The one place a pending decision is drawn: docked directly above the message box, one at a
 * time with a "1 of N" pager. `Esc` or Later folds it to a single line so the transcript stays
 * readable; a decision the shelf has not shown before unfolds it again.
 */
export function DockedDecisionShelf({ items, className }: { items: readonly DecisionShelfItem[]; className?: string }) {
  const dc = chatDensityClasses(useChatDensity());
  // Deduplicate by stable item id (first wins) so universal inbox asks and OMO/provider cards
  // coexist without ever rendering duplicate cards for the same pending decision.
  const uniqueItems: DecisionShelfItem[] = [];
  const seenIds = new Set<string>();
  for (const item of items) {
    if (!seenIds.has(item.id)) {
      seenIds.add(item.id);
      uniqueItems.push(item);
    }
  }
  const [at, setAt] = useStablePick(uniqueItems.map((item) => item.id));
  const [folded, setFolded] = useState(false);
  const seen = useRef<Set<string>>(new Set());
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const showRef = useRef<HTMLButtonElement | null>(null);

  const ids = uniqueItems.map((item) => item.id).join("\u0000");
  useEffect(() => {
    let fresh: number | null = null;
    uniqueItems.forEach((item, at) => {
      if (!seen.current.has(item.id)) {
        seen.current.add(item.id);
        if (fresh === null) fresh = at;
      }
    });
    // An open shelf stays on the decision being read; the pager counts the new one.
    if (fresh !== null && folded) {
      setFolded(false);
      setAt(fresh);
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

  const current = uniqueItems[at] ?? null;

  if (!current) return null;
  const count = uniqueItems.length;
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
            {tr("Show", "보기")}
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
      data-testid="decision-shelf"
      data-decision-kind={current.kind ?? "custom"}
      aria-label={CHAT_COPY.decisionsWaiting}
      className={cn(tray, "flex min-h-0 flex-col", className)}
      onKeyDown={(event) => {
        if (event.key === "Escape" && !event.defaultPrevented) {
          event.preventDefault();
          fold();
          return;
        }
        const editable =
          event.target instanceof HTMLInputElement || event.target instanceof HTMLTextAreaElement;
        if (editable || count < 2) return;
        if (event.key === "ArrowLeft") setAt((at - 1 + count) % count);
        if (event.key === "ArrowRight") setAt((at + 1) % count);
      }}
    >
      <header className={cn("flex shrink-0 items-center gap-2 border-b border-chat-border", dc.decisionShelfHeader)}>
        {dot}
        <span data-testid="decision-shelf-label" className="min-w-0 flex-1 truncate font-medium text-chat-foreground-secondary">
          {current.label}
        </span>
        {count > 1 && (
          <span className="flex items-center gap-0.5 text-chat-foreground-tertiary">
            <button
              type="button"
              data-testid="decision-shelf-prev"
              aria-label={CHAT_COPY.previousDecision}
              aria-keyshortcuts="ArrowLeft"
              onClick={() => setAt((at - 1 + count) % count)}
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
              aria-label={CHAT_COPY.nextDecision}
              aria-keyshortcuts="ArrowRight"
              onClick={() => setAt((at + 1) % count)}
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
          {CHAT_COPY.later}
        </button>
      </header>
      <div ref={bodyRef} key={current.id} data-testid="decision-shelf-body" className="max-h-[50vh] min-h-0 overflow-y-auto scrollbar-sleek [@media(max-height:640px)]:max-h-[60vh]">
        <InDecisionShelf.Provider value={true}>{current.content}</InDecisionShelf.Provider>
      </div>
    </section>
  );
}
