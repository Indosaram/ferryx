import { cn } from '../../lib/cn';
import { SupervisorMark } from './StatusLine';
import type { SetupCardProps } from './types';

import { tr } from "../../mail/app/i18n/language";
export function SetupCard({ computer, touch, onTurnOn, pending, error, blocked }: SetupCardProps) {
  return (
    <section
      aria-label={tr("Supervisor setup", "수퍼바이저 설정")}
      data-testid="setup-card"
      className={cn(
        'flex flex-col gap-3',
        touch ? 'rounded-[20px] bg-chat-surface-raised p-[18px]' : 'rounded-xl border border-border bg-card p-4',
      )}
    >
      <div className="flex items-center gap-2">
        <SupervisorMark />
        <h2 className={cn('font-semibold', touch ? 'text-phone-title text-chat-foreground' : 'text-sm text-foreground')}>
          Turn on the supervisor on {computer}
        </h2>
      </div>
      <p className={cn(touch ? 'text-phone-body text-chat-foreground-secondary' : 'text-xs text-muted-foreground')}>
        {tr("It answers routine questions, retries errors and brings you only the decisions that need you.", "일상적인 질문에 답하고 오류를 재시도하며, 내가 결정해야 할 일만 가져옵니다.")}
      </p>
      <p className={cn(touch ? 'text-phone-body text-chat-foreground-secondary' : 'text-xs text-muted-foreground')}>
        {tr("It never does anything irreversible on its own: deleting, pushing or migrating a database always waits for you.", "되돌릴 수 없는 일은 혼자 하지 않습니다. 삭제, 푸시, 데이터베이스 마이그레이션은 항상 내 확인을 기다립니다.")}
      </p>
      {blocked ? (
        <p role="status" data-testid="setup-blocked" className={cn('text-status-warning', touch ? 'text-sm' : 'text-xs')}>
          {blocked}
        </p>
      ) : (
        <button
          type="button"
          onClick={onTurnOn}
          disabled={pending}
          className={cn(
            'inline-flex items-center justify-center self-start font-semibold transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50',
            touch
              ? 'min-h-12 w-full rounded-xl bg-chat-primary px-4 text-phone-input text-chat-primary-foreground hover:bg-chat-primary/90'
              : 'min-h-8 rounded-md bg-primary px-4 text-sm font-medium text-primary-foreground hover:bg-primary/90',
          )}
        >
          {tr("Turn on", "켜기")}
        </button>
      )}
      {error ? (
        <p role="alert" className={cn('text-status-warning', touch ? 'text-sm' : 'text-xs')}>
          {error}
        </p>
      ) : null}
    </section>
  );
}
