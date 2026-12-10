import { cn } from '../../lib/cn';
import { SupervisorMark } from './StatusLine';
import type { SetupCardProps } from './types';

export function SetupCard({ computer, touch, onTurnOn, pending, error }: SetupCardProps) {
  return (
    <section
      aria-label="Supervisor setup"
      data-testid="setup-card"
      className={cn(
        'flex flex-col gap-3',
        touch ? 'rounded-[20px] bg-chat-surface-raised p-[18px]' : 'rounded-xl border border-border bg-card p-4',
      )}
    >
      <div className="flex items-center gap-2">
        <SupervisorMark />
        <h2 className={cn('font-semibold', touch ? 'text-[17px] text-chat-foreground' : 'text-sm text-foreground')}>
          Turn on the supervisor on {computer}
        </h2>
      </div>
      <p className={cn(touch ? 'text-[15px] leading-[20px] text-chat-foreground-secondary' : 'text-xs text-muted-foreground')}>
        It answers routine questions, retries errors and brings you only the decisions that need you.
      </p>
      <p className={cn(touch ? 'text-[15px] leading-[20px] text-chat-foreground-secondary' : 'text-xs text-muted-foreground')}>
        It never does anything irreversible on its own: deleting, pushing or migrating a database always waits for you.
      </p>
      <button
        type="button"
        onClick={onTurnOn}
        disabled={pending}
        className={cn(
          'inline-flex items-center justify-center self-start font-semibold transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50',
          touch
            ? 'min-h-12 w-full rounded-[13px] bg-chat-primary px-4 text-[16px] text-chat-primary-foreground hover:bg-chat-primary/90'
            : 'min-h-8 rounded-md bg-primary px-4 text-sm font-medium text-primary-foreground hover:bg-primary/90',
        )}
      >
        Turn on
      </button>
      {error ? (
        <p role="alert" className={cn('text-status-warning', touch ? 'text-sm' : 'text-xs')}>
          {error}
        </p>
      ) : null}
    </section>
  );
}
