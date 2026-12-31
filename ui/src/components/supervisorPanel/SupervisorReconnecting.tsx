// What every supervisor surface shows while the supervisor is out of touch or moving: a spinner.
// It names no computer and no reason and offers no button, because the app reconnects by itself.
import { Loader2 } from 'lucide-react';

import { cn } from '../../lib/cn';
import { reconnectingText } from '../../lib/supervisorConnection';

export function SupervisorReconnecting({ fill, className }: {
  /** Centered in the space left, where there is nothing else to show; otherwise one line. */
  readonly fill?: boolean;
  readonly className?: string;
}) {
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
