// Copyright 2026 Maho Browser. All rights reserved.

import {AlertTriangle, Loader2, RefreshCw} from 'lucide-react';

import {Alert, AlertDescription} from '../ui/alert';
import {Button} from '../ui/button';
import {Card} from '../ui/card';
import type {MailOnboardingStringLookup} from './mail_onboarding_api';
import type {ProviderId} from './mail_onboarding_config';

type MailOnboardingOAuthWaitingProps = {
  readonly copy: MailOnboardingStringLookup;
  readonly selectedProvider: ProviderId | null;
  readonly error: string | null;
  readonly onCancel: () => void;
  /** Starts a fresh sign-in, which opens the consent page again (the tab was closed or blocked). */
  readonly onRetry: () => void;
};

export function MailOnboardingOAuthWaiting({copy, selectedProvider, error, onCancel, onRetry}: MailOnboardingOAuthWaitingProps) {
  return (
    <Card className="flex flex-col items-center gap-5 bg-background/60 p-8 text-center shadow-sm border border-border rounded-xl">
      <Loader2 className="size-10 animate-spin text-muted-foreground" aria-hidden="true" />
      <div>
        <h2 className="text-base font-semibold text-foreground">{copy('onboarding.oauthWaitingTitle', 'Waiting for authorization…')}</h2>
        <p className="mt-2 text-xs text-muted-foreground">
          {copy('onboarding.oauthWaitingBody', 'Complete sign-in to {{provider}} in the new tab.', {
            provider: selectedProvider === 'gmail' ? 'Google' : 'Microsoft',
          })}
        </p>
      </div>
      {error ? (
        <Alert variant="destructive" className="text-left">
          <AlertTriangle className="size-3.5" />
          <AlertDescription className="text-xs">{error}</AlertDescription>
        </Alert>
      ) : null}
      <div className="flex flex-wrap items-center justify-center gap-2">
        <Button type="button" variant="outline" size="sm" onClick={onRetry}>
          <RefreshCw aria-hidden="true" />
          {copy('onboarding.oauthReopen', 'Open sign-in page again')}
        </Button>
        <Button type="button" variant="ghost" size="sm" onClick={onCancel}>
          {copy('common.cancel', 'Cancel')}
        </Button>
      </div>
    </Card>
  );
}
