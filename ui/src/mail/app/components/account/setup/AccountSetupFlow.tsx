import { useState } from 'react';
import { Check } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { OAuthStep } from './OAuthStep';
import { CredentialsStep } from './CredentialsStep';
import { SuccessStep } from './SuccessStep';
import { ProviderStep } from './ProviderStep';
import { ExchangeSetup } from './ExchangeSetup';
import { TranslationSetupStep } from './TranslationSetupStep';
import { MicrosoftGraphSwitch } from '../MicrosoftGraphSwitch';
import type { MailAlertsApi } from '../../../../mailAlerts';
import { FastAlertsOffer } from '../../../../settings/fast_alerts_offer';
import { getMailTransport, type MailTransport } from '../../../../shellTransport';

import {
  isOAuthProvider,
  type OAuthProviderId,
  type ProviderId,
  type SetupStep,
} from '../../../../common/mail/mail_onboarding_config';

export type { OAuthProviderId, ProviderId, SetupStep };

interface AccountSetupFlowProps {
  onComplete: (accountId: string) => void;
  /** Fires as soon as the account exists, before the remaining setup steps. */
  onAccountCreated?: (accountId: string) => void;
  onCancel?: () => void;
}

export function AccountSetupFlow({ onComplete, onAccountCreated }: AccountSetupFlowProps) {
  const { t } = useTranslation();
  const [step, setStep] = useState<SetupStep | 'exchange'>('provider');
  const [selectedProvider, setSelectedProvider] = useState<ProviderId | null>(null);
  const [accountId, setAccountId] = useState<string | null>(null);
  // Only the phone's transport offers alerts.
  const [alerts] = useState(() => (getMailTransport() as MailTransport & { readonly alerts?: MailAlertsApi }).alerts);

  const steps = [
    {
      key: 'provider',
      label: t('onboarding.stepProvider'),
      active: step === 'provider',
    },
    {
      key: 'connect',
      label: t('onboarding.stepConnect'),
      active: step === 'oauth' || step === 'credentials' || step === 'exchange',
    },
    {
      key: 'translation',
      label: t('onboarding.stepTranslation'),
      active: step === 'translation',
    },
    {
      key: 'done',
      label: t('onboarding.stepDone'),
      active: step === 'success',
    },
  ];

  const activeIndex = steps.findIndex((stepItem) => stepItem.active);

  function handleProviderSelect(provider: ProviderId) {
    setSelectedProvider(provider);
    if (isOAuthProvider(provider)) {
      setStep('oauth');
    } else {
      setStep('credentials');
    }
  }

  function handleSuccess(id: string) {
    setAccountId(id);
    onAccountCreated?.(id);
    setStep('translation');
  }

  function handleTranslationDone() {
    setStep('success');
  }

  function handleBack() {
    setStep('provider');
    setSelectedProvider(null);
  }

  function handleDone() {
    if (accountId) onComplete(accountId);
  }

  return (
    <div className="flex w-full flex-col rounded-2xl border border-border bg-card/40 p-5 shadow-sm backdrop-blur-sm sm:p-6">
      <ol className="mb-6 flex items-start sm:mb-7">
        {steps.map((stepItem, index) => {
          const isActive = stepItem.active;
          const isDone = activeIndex > index;

          return (
            <li key={stepItem.key} className="flex min-w-0 flex-1 items-center last:flex-none" aria-current={isActive ? 'step' : undefined}>
              <div className="flex flex-col items-center gap-2">
                <div
                  className={`flex h-8 w-8 items-center justify-center rounded-full border text-sm font-semibold transition-colors ${
                    isActive
                      ? 'border-primary bg-primary text-primary-foreground'
                      : isDone
                        ? 'border-primary/40 bg-primary/10 text-primary'
                        : 'border-border bg-card text-muted-foreground'
                  }`}
                >
                  {isDone ? <Check size={16} strokeWidth={3} aria-hidden="true" /> : index + 1}
                </div>
                <span className={`text-xs font-medium ${isActive ? 'text-primary' : isDone ? 'text-foreground' : 'text-muted-foreground'}`}>
                  {stepItem.label}
                </span>
              </div>

              {index < steps.length - 1 && (
                <div className={`mx-3 mt-4 h-px min-w-3 flex-1 ${isDone ? 'bg-primary/40' : 'bg-border'}`} aria-hidden="true" />
              )}
            </li>
          );
        })}
      </ol>

      <div>
        {selectedProvider === 'outlook' && accountId && <MicrosoftGraphSwitch accountId={accountId} />}
        {alerts && accountId && (step === 'translation' || step === 'success') && <FastAlertsOffer api={alerts} accountId={accountId} />}
        {step === 'provider' && <ProviderStep onSelect={handleProviderSelect} onExchange={() => setStep('exchange')} />}
        {step === 'exchange' && <ExchangeSetup onBack={handleBack} onSuccess={handleSuccess} />}
        {step === 'oauth' && selectedProvider && isOAuthProvider(selectedProvider) && (
          <OAuthStep
            provider={selectedProvider}
            onBack={handleBack}
            onSuccess={handleSuccess}
          />
        )}
        {step === 'credentials' && (
          <CredentialsStep
            providerHint={selectedProvider}
            onSuccess={handleSuccess}
            onBack={handleBack}
          />
        )}
        {step === 'translation' && (
          <TranslationSetupStep
            onComplete={handleTranslationDone}
            onSkip={handleTranslationDone}
          />
        )}
        {step === 'success' && <SuccessStep onDone={handleDone} />}
      </div>
    </div>
  );
}
