import {
  Ban,
  ChevronRight,
  CircleCheck,
  MessageSquare,
  Play,
  RotateCw,
  SlidersHorizontal,
  Square,
  TriangleAlert,
  type LucideIcon,
} from 'lucide-react';
import { useId, useState } from 'react';

import type { ActionKind } from '../../lib/supervisorPanel/contract';
import { cn } from '../../lib/cn';
import { SUPERVISOR_COPY } from './copy';
import type { ActionLogLine, ActionLogProps } from './types';
import { localized, resolveMailLanguage, tr } from '../../mail/app/i18n/language';

const LINK =
  'rounded-sm text-muted-foreground underline underline-offset-2 transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring';

const KIND_LABEL = localized<Record<ActionKind, string>>({
  en: { answered: 'Answered', retried: 'Retried', resumed: 'Resumed', cancelled: 'Cancelled', stopped: 'Stopped', ruleChanged: 'Rule changed', finished: 'Finished', escalated: 'Escalated' },
  ko: { answered: '답함', retried: '재시도함', resumed: '다시 시작함', cancelled: '취소함', stopped: '중지함', ruleChanged: '규칙 바꿈', finished: '끝남', escalated: '보고함' },
});

const KIND_ICON: Record<ActionKind, { icon: LucideIcon; tone: string }> = {
  answered: { icon: MessageSquare, tone: 'text-status-working' },
  retried: { icon: RotateCw, tone: 'text-status-working' },
  resumed: { icon: Play, tone: 'text-status-working' },
  cancelled: { icon: Ban, tone: 'text-muted-foreground' },
  stopped: { icon: Square, tone: 'text-muted-foreground' },
  ruleChanged: { icon: SlidersHorizontal, tone: 'text-muted-foreground' },
  finished: { icon: CircleCheck, tone: 'text-status-success' },
  escalated: { icon: TriangleAlert, tone: 'text-status-warning' },
};

/**
 * One timeline entry: kind icon on the rail, the summary with its times, then Why (the basis,
 * folded) and Undo. The rail runs from this icon to the next entry's; the last entry has none.
 */
export function LogLine({ line, touch, onUndo }: { line: ActionLogLine; touch?: boolean; onUndo: (id: number) => void }) {
  const [why, setWhy] = useState(false);
  const basisId = useId();
  const kind = KIND_ICON[line.kind];
  const Icon = kind.icon;
  return (
    <li
      data-testid="action-log-line"
      data-kind={line.kind}
      className={cn(
        'group/line relative flex gap-2.5 pb-3 leading-snug text-muted-foreground last:pb-0',
        touch ? 'text-sm' : 'text-xs',
      )}
    >
      <span
        aria-hidden
        className="absolute bottom-0 left-[9.5px] top-6 w-px bg-border group-last/line:hidden"
      />
      <span
        role="img"
        aria-label={KIND_LABEL[line.kind]}
        className={cn('relative grid size-5 shrink-0 place-items-center rounded-full border border-border bg-muted', kind.tone)}
      >
        <Icon aria-hidden className="size-3" />
      </span>
      <div className="flex min-w-0 flex-1 flex-col gap-1">
        <div className="flex items-start gap-2">
          <p className="min-w-0 flex-1 pt-0.5">
            <span className="font-medium text-foreground">{line.summary}</span>
            {line.unverified ? (
              <span className="ml-1.5 rounded-sm bg-muted px-1.5 py-0.5 text-xs text-muted-foreground">{tr("Unverified", "미확인")}</span>
            ) : null}
          </p>
          <span className="shrink-0 whitespace-nowrap pt-0.5 text-xs tabular-nums" title={line.timeLabel}>
            {line.ageLabel}
          </span>
        </div>
        <div className={cn('flex items-center gap-3 text-xs', touch && 'gap-1 text-sm')}>
          <span className="tabular-nums">{line.timeLabel}</span>
          <button
            type="button"
            aria-expanded={why}
            aria-controls={why ? basisId : undefined}
            aria-label={`${resolveMailLanguage() === 'ko' ? '이유' : 'Why'}: ${line.summary}`}
            onClick={() => setWhy((v) => !v)}
            className={cn(
              'inline-flex items-center gap-0.5 rounded-sm text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring',
              touch && 'min-h-11 min-w-11 px-2',
            )}
          >
            <ChevronRight
              aria-hidden
              className={cn('size-3 transition-transform motion-reduce:transition-none', why && 'rotate-90')}
            />
            {resolveMailLanguage() === 'ko' ? '이유' : 'Why'}
          </button>
          {line.undoable ? (
            <button
              type="button"
              aria-label={`${SUPERVISOR_COPY.undo}: ${line.summary}`}
              onClick={() => onUndo(line.id)}
              className={cn(LINK, touch && 'min-h-11 min-w-11 px-2')}
            >
              {SUPERVISOR_COPY.undo}
            </button>
          ) : null}
        </div>
        {why ? (
          <p
            id={basisId}
            className="animate-enter rounded-md border-l-2 border-border bg-muted/50 px-2.5 py-1.5 text-muted-foreground motion-reduce:animate-none"
          >
            {line.basis}
          </p>
        ) : null}
      </div>
    </li>
  );
}

export function ActionLog({ entries, touch, onUndo }: ActionLogProps) {
  const [all, setAll] = useState(false);
  const headingId = useId();
  const shown = all ? entries : entries.slice(0, 2);
  return (
    <section aria-labelledby={headingId} className="flex flex-col gap-2.5">
      <div className="flex items-center gap-1.5">
        <h2 id={headingId} className={cn('flex-1 font-medium text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
          {SUPERVISOR_COPY.doneToday}
        </h2>
        <span className={cn('tabular-nums text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
          {entries.length}
        </span>
        {entries.length > 2 ? (
          <button
            type="button"
            aria-expanded={all}
            onClick={() => setAll((v) => !v)}
            className={cn(LINK, touch ? 'min-h-11 min-w-11 px-2 text-sm' : 'text-xs')}
          >
            {resolveMailLanguage() === 'ko' ? (all ? '접기' : `전체 ${entries.length}`) : all ? 'Less' : `All ${entries.length}`}
          </button>
        ) : null}
      </div>
      {entries.length === 0 ? (
        <p className={cn('rounded-lg bg-card px-3 py-3 text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
          {SUPERVISOR_COPY.doneTodayEmpty}
        </p>
      ) : (
        <ol className="flex flex-col">
          {shown.map((line) => (
            <LogLine key={line.id} line={line} touch={touch} onUndo={onUndo} />
          ))}
        </ol>
      )}
    </section>
  );
}
