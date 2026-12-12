// Copyright 2026 Maho Browser. All rights reserved.

import type { MailAccount, MailOnboardingStringLookup } from './mail_onboarding_api';
import {defaultMailOnboardingStringLookup} from './mail_onboarding_api';

interface MailOnboardingSidebarProps {
  readonly accounts: readonly MailAccount[];
  readonly t?: MailOnboardingStringLookup;
}

export function MailOnboardingSidebar({ accounts, t = defaultMailOnboardingStringLookup }: MailOnboardingSidebarProps) {
  return (
    <>
      <h1 className="text-2xl font-bold tracking-tight">{t('onboarding.sidebarTitle', 'Bring your inbox to Ferryx')}</h1>
      <p className="text-sm text-muted-foreground">{t('onboarding.sidebarBody', 'Connect an account now so Mail is ready when you finish setup.')}</p>
      <p className="text-sm text-muted-foreground">
        {accounts.length > 0
          ? t(
              'onboarding.sidebarConnectedCount',
              accounts.length === 1 ? '{{count}} account connected.' : '{{count}} accounts connected.',
              {count: accounts.length},
            )
          : t('onboarding.sidebarSkipBody', 'You can skip this step and add accounts later.')}
      </p>
    </>
  );
}
