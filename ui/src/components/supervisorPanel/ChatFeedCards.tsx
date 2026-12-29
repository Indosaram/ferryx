// The supervisor's cards in a desktop-density chat (the sidebar and the wide remote): a session that
// waits, holds a draft or carries a goal, live handling with its Stop, and the paused and
// unsupervised-computers notices.
import { Ellipsis, Pause } from "lucide-react";

import { cn } from "../../lib/cn";
import type { PanelActionResult } from "../../lib/supervisorPanel/actions";
import type { LegacyGoal } from "../../lib/supervisorPanel/legacyGoals";
import type { ActionView, SessionRowView } from "../../lib/supervisorPanel/model";
import { Button } from "../ui/button";
import { OverflowMenu, StopControl, type ActionFeedback, type MenuItem } from "./controls";
import { SUPERVISOR_COPY } from "./copy";
import { SESSION_GLYPH } from "./PanelSurface";
import { DeliveryPill, HeldDraftIndicator, SnoozedPill, type HeldDraftControls } from "./Rows";
import { StatusGlyph } from "./StatusGlyph";

import { tr } from "../../mail/app/i18n/language";
const CARD = "rounded-xl border border-chat-border bg-chat-surface-raised";

export function SessionFeedCard({
  row,
  goal,
  snoozedLabel,
  heldDraft,
  menuItems = [],
  onOpen,
}: {
  readonly row: SessionRowView;
  readonly goal?: LegacyGoal;
  readonly snoozedLabel?: string | null;
  readonly heldDraft?: HeldDraftControls | null;
  readonly menuItems?: readonly MenuItem[];
  readonly onOpen: () => void;
}) {
  const line = row.reason ?? row.why;
  return (
    <article
      data-testid={row.waiting ? "waiting-row" : "session-feed-row"}
      aria-label={row.waiting ? `${row.title} is waiting` : row.title}
      className={cn("flex flex-col gap-2 p-3", CARD)}
    >
      <div className="flex items-center gap-1.5">
        <StatusGlyph state={SESSION_GLYPH[row.glyph]} />
        <p className="min-w-0 flex-1 truncate text-[13px] font-medium text-chat-foreground">
          {row.title}
          {row.hostLabel ? <span className="font-normal text-chat-foreground-secondary">{` · ${row.hostLabel}`}</span> : null}
        </p>
        {row.age ? <span className="shrink-0 text-xs tabular-nums text-chat-foreground-secondary">{row.age}</span> : null}
      </div>
      {line ? <p className="text-[13px] leading-snug text-chat-foreground">{line}</p> : null}
      {goal ? (
        <p data-testid="session-goal" data-paused={goal.paused ? "true" : "false"} className="text-xs text-chat-foreground-secondary">
          {goal.paused ? tr("Supervisor paused: ", "수퍼바이저 일시 중지됨: ") : tr("Supervisor: ", "수퍼바이저: ")}
          {goal.text}
        </p>
      ) : null}
      {snoozedLabel || row.delivery ? (
        <span className="flex flex-wrap gap-1">
          {snoozedLabel ? <SnoozedPill label={snoozedLabel} /> : null}
          {row.delivery ? <DeliveryPill delivery={row.delivery} /> : null}
        </span>
      ) : null}
      {heldDraft ? <HeldDraftIndicator heldDraft={heldDraft} /> : null}
      <div className="flex items-center gap-2">
        <Button type="button" size="sm" aria-label={tr(`Open ${row.title} terminal`, `${row.title} 터미널 열기`)} onClick={onOpen} className="h-7 font-semibold">
          {SUPERVISOR_COPY.openTerminal}
        </Button>
        <OverflowMenu label={tr(`Actions for ${row.title}`, `${row.title} 메뉴`)} trigger={<Ellipsis aria-hidden className="size-4" />} items={menuItems} />
      </div>
    </article>
  );
}

export function HandlingFeedCard({
  entry,
  title,
  onStop,
  feedback,
}: {
  readonly entry: ActionView;
  /** The session's title, named by the stop's confirmation. */
  readonly title?: string;
  readonly onStop?: () => Promise<PanelActionResult>;
  readonly feedback: ActionFeedback;
}) {
  return (
    <div data-testid="handling-row" className={cn("flex flex-wrap items-center gap-2 px-3 py-2", CARD)}>
      <StatusGlyph state="working" />
      <span className="min-w-0 flex-1 text-[13px] text-chat-foreground">{entry.summary}</span>
      {onStop ? <StopControl title={title ?? entry.summary} onStop={onStop} feedback={feedback} /> : null}
    </div>
  );
}

/** The computers the supervisor cannot act on, with what to do about it. */
export function UnsupervisedNotice({ text }: { readonly text: string }) {
  return (
    <p data-testid="unsupervised-notice" className={cn("px-3 py-2 text-xs text-chat-foreground-secondary", CARD)}>
      {text}
    </p>
  );
}

export function PausedNotice({ disabled, onResume }: { readonly disabled: boolean; readonly onResume: () => void }) {
  return (
    <div className={cn("flex items-center gap-2.5 px-3 py-2", CARD)}>
      <Pause aria-hidden className="size-4 shrink-0 text-chat-foreground-secondary" />
      <div className="min-w-0 flex-1">
        <p className="text-[13px] font-semibold text-chat-foreground">{SUPERVISOR_COPY.paused}</p>
        <p className="text-xs text-chat-foreground-secondary">{SUPERVISOR_COPY.pausedDetail}</p>
      </div>
      <Button type="button" size="sm" disabled={disabled} onClick={onResume} className="h-7">
        {tr("Resume", "재개")}
      </Button>
    </div>
  );
}
