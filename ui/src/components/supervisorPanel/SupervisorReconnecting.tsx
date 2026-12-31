// What every supervisor surface shows while the supervisor is out of touch or moving: a spinner.
// When waiting cannot fix it (update or pairing required), it shows one sentence and one button
// to open machine settings while the caller keeps retrying so it clears by itself once fixed.
import { Loader2, Settings2 } from 'lucide-react';

import { openMachineSettings } from '../../lib/browserExtensions';
import { cn } from '../../lib/cn';
import { reconnectingText, supervisorActionNeeded, supervisorActionText } from '../../lib/supervisorConnection';
import { tr } from '../../mail/app/i18n/language';
import { Button } from '../ui/button';

export function SupervisorReconnecting({ fill, className, error, onOpenMachines }: {
  /** Centered in the space left, where there is nothing else to show; otherwise one line. */
  readonly fill?: boolean;
  readonly className?: string;
  /** Last error from the read; update- or pairing-required errors show one sentence and a button instead of a spinner. */
  readonly error?: unknown;
  /** Overrides opening Settings > Remote / machines; pass null when no such screen exists. */
  readonly onOpenMachines?: (() => void) | null;
}) {
  const action = supervisorActionNeeded(error);
  if (action) {
    const open = onOpenMachines === undefined ? openMachineSettings : onOpenMachines;
    return (
      <div
        role="status"
        data-testid="supervisor-reconnecting"
        data-action={action.kind}
        className={cn(
          'flex items-center text-muted-foreground',
          fill ? 'min-h-0 flex-1 flex-col justify-center gap-3 p-6 text-center text-sm' : 'flex-wrap gap-2 text-xs',
          className,
        )}
      >
        <span>{supervisorActionText(action)}</span>
        {open ? (
          <Button
            type="button"
            size="sm"
            variant="secondary"
            data-testid="supervisor-open-machine-settings"
            onClick={open}
            className="h-7 shrink-0 gap-1.5 text-xs"
          >
            <Settings2 aria-hidden className="size-3.5" />
            <span>{tr('Open machine settings', '컴퓨터 설정 열기')}</span>
          </Button>
        ) : null}
      </div>
    );
  }
  return (
    <div
      role="status"
      data-testid="supervisor-reconnecting"
      className={cn(
        'flex items-center text-muted-foreground',
        fill ? 'min-h-0 flex-1 flex-col justify-center gap-3 p-6 text-sm' : 'gap-2 text-xs',
        className,
      )}
    >
      <Loader2 aria-hidden className={cn('shrink-0 animate-spin motion-reduce:animate-none', fill ? 'size-6' : 'size-3.5')} />
      <span>{reconnectingText()}</span>
    </div>
  );
}
