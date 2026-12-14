// Copyright 2026 Maho Browser. All rights reserved.

import {Check} from 'lucide-react';

import {cn} from '../../app/lib/utils';
import type {MailOnboardingStepKey, MailOnboardingStringLookup} from './mail_onboarding_api';
import type {SetupStep} from './mail_onboarding_config';
import {isStepperStepActive, stepLabel} from './mail_onboarding_strings';

type MailOnboardingStepperProps = {
  readonly steps: readonly MailOnboardingStepKey[];
  readonly step: SetupStep;
  readonly copy: MailOnboardingStringLookup;
};

export function MailOnboardingStepper({steps, step, copy}: MailOnboardingStepperProps) {
  const activeIndex = steps.findIndex(stepKey => isStepperStepActive(stepKey, step));
  return (
    <ol className="mx-auto mb-4 flex w-full max-w-lg items-start py-2">
      {steps.map((stepKey, index) => {
        const isActive = index === activeIndex;
        const isDone = activeIndex > index;
        return (
          <li key={stepKey} className="flex min-w-0 flex-1 items-center last:flex-none" aria-current={isActive ? 'step' : undefined}>
            <div className="flex shrink-0 flex-col items-center gap-1.5">
              <div
                className={cn(
                  'flex size-7 aspect-square shrink-0 items-center justify-center rounded-full border text-xs font-semibold transition-colors',
                  isActive
                    ? 'border-primary bg-primary text-primary-foreground'
                    : isDone
                      ? 'border-primary/40 bg-primary/10 text-primary'
                      : 'border-border bg-card text-muted-foreground',
                )}
              >
                {isDone ? <Check className="size-3.5" strokeWidth={3} aria-hidden="true" /> : index + 1}
              </div>
              <span className={cn('text-xs font-medium', isActive ? 'text-primary font-semibold' : isDone ? 'text-foreground' : 'text-muted-foreground')}>
                {stepLabel(stepKey, copy)}
              </span>
            </div>
            {index < steps.length - 1 && (
              <div className={cn('mx-2 mt-3.5 h-px min-w-2 flex-1', isDone ? 'bg-primary/40' : 'bg-border')} aria-hidden="true" />
            )}
          </li>
        );
      })}
    </ol>
  );
}
