import { Bot, Ellipsis, Pause, Play } from 'lucide-react';

import { cn } from '../../lib/cn';
import { SUPERVISOR_COPY } from './copy';
import { OverflowMenu } from './controls';
import { StatusGlyph } from './StatusGlyph';
import type { StatusLineProps } from './types';

import { tr } from "../../mail/app/i18n/language";
/** The supervisor's one mark on every surface: the same robot the phone's tab shows. */
export function SupervisorMark({ className }: { className?: string }) {
  return (
    <span
      aria-hidden="true"
      className={cn(
        'grid size-5 shrink-0 place-items-center rounded-md bg-primary text-primary-foreground',
        className,
      )}
    >
      <Bot className="size-[70%]" />
    </span>
  );
}

export function StatusLine({ summary, headline, detail, clear, paused, pausing, onTogglePause, touch }: StatusLineProps) {
  return (
    <div className="flex flex-col gap-3" data-testid="supervisor-status-line">
      <div className="flex items-center gap-2.5">
        <SupervisorMark className="size-7 rounded-lg" />
        <div className="min-w-0 flex-1">
          <p className="text-sm font-semibold text-foreground">{SUPERVISOR_COPY.title}</p>
          <p className="truncate text-xs text-muted-foreground">{summary}</p>
        </div>
        {/* Pause sits in the same "More" menu as on the desktop workspace and the phone. */}
        <OverflowMenu
          label={tr("More supervisor actions", "수퍼바이저 작업 더보기")}
          touch={touch}
          trigger={<Ellipsis aria-hidden className="size-4" />}
          items={[
            {
              label: paused ? SUPERVISOR_COPY.resume : SUPERVISOR_COPY.pause,
              icon: paused ? <Play aria-hidden className="size-3.5" /> : <Pause aria-hidden className="size-3.5" />,
              disabled: pausing,
              onSelect: onTogglePause,
            },
          ]}
        />
      </div>
      <p className={cn('flex items-center gap-2 text-muted-foreground', touch ? 'text-sm' : 'text-[13px]')}>
        {clear && <StatusGlyph state="done" />}
        <span>
          <span className="font-semibold text-foreground">{headline}</span>
          {detail ? ` ${detail}` : null}
        </span>
      </p>
    </div>
  );
}
