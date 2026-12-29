import { useState } from 'react';

import { cn } from '../../lib/cn';
import type { BlockerKind, BlockerLine } from '../../lib/supervisorPanel/model';
import { StatusGlyph } from './StatusGlyph';
import type { GlyphState } from './types';

import { tr } from "../../mail/app/i18n/language";
const BLOCKER_GLYPH: Record<BlockerKind, GlyphState> = {
  failed: 'failed',
  decision: 'needs',
  waiting: 'needs',
  stalled: 'working',
};

const COLLAPSED_COUNT = 3;

/**
 * "What is stuck on what" in one glance: one line per stuck session, worst first. Each line
 * opens its session; past three the rest fold behind "+N more".
 */
export function BlockerSummary({
  blockers,
  onOpen,
  touch,
}: {
  blockers: readonly BlockerLine[];
  onOpen: (sessionRef: string) => void;
  touch?: boolean;
}) {
  const [expanded, setExpanded] = useState(false);
  if (blockers.length === 0) return null;
  const shown = expanded ? blockers : blockers.slice(0, COLLAPSED_COUNT);
  const hidden = blockers.length - shown.length;
  return (
    <ul aria-label={tr("Stuck", "막힘")} data-testid="supervisor-blockers" className="flex flex-col gap-0.5">
      {shown.map((line) => (
        <li key={line.sessionRef}>
          <button
            type="button"
            data-testid="blocker-line"
            data-kind={line.kind}
            onClick={() => onOpen(line.sessionRef)}
            className={cn(
              'flex w-full items-center gap-2 rounded-md px-1.5 text-left transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring',
              touch ? 'min-h-11 text-sm' : 'min-h-7 text-xs',
            )}
          >
            <StatusGlyph state={BLOCKER_GLYPH[line.kind]} className="size-3.5 shrink-0" />
            <span className="min-w-0 flex-1 truncate">
              <span className="font-medium text-foreground">{line.title}</span>
              <span className="text-muted-foreground">{` \u2014 ${line.text}`}</span>
            </span>
          </button>
        </li>
      ))}
      {hidden > 0 ? (
        <li>
          <button
            type="button"
            onClick={() => setExpanded(true)}
            className={cn(
              'rounded-md px-1.5 text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring',
              touch ? 'min-h-11 text-sm' : 'min-h-7 text-xs',
            )}
          >
            {`+${hidden} more`}
          </button>
        </li>
      ) : null}
    </ul>
  );
}
