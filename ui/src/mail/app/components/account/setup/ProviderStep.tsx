import { useState } from 'react';
import { ChevronDown, ChevronUp } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import {
  isPrimaryProviderId,
  PROVIDERS,
  type ProviderId,
} from '../../../../common/mail/mail_onboarding_config';
import { GmailIcon, OutlookIcon, YahooIcon, ICloudIcon, FastmailIcon, ZohoIcon, AolIcon, GmxIcon, YandexIcon, NaverIcon, OtherProviderIcon } from './ProviderIcons';
import { Button } from '../../ui';

interface ProviderStepProps {
  onSelect: (provider: ProviderId) => void;
  /** Offers an on-premises Exchange mailbox. */
  onExchange?: () => void;
}

const PROVIDER_ICONS: Partial<Record<ProviderId, React.ReactNode>> = {
  gmail: <GmailIcon size={28} />,
  outlook: <OutlookIcon size={28} />,
  yahoo: <YahooIcon size={28} />,
  icloud: <ICloudIcon size={28} />,
  fastmail: <FastmailIcon size={28} />,
  zoho: <ZohoIcon size={28} />,
  aol: <AolIcon size={28} />,
  gmx: <GmxIcon size={28} />,
  yandex: <YandexIcon size={28} />,
  naver: <NaverIcon size={28} />,
  other: <OtherProviderIcon size={28} />,
};

export function ProviderStep({ onSelect, onExchange }: ProviderStepProps) {
  const { t } = useTranslation();
  const [showAllProviders, setShowAllProviders] = useState(false);

  const visibleProviders = showAllProviders
    ? PROVIDERS
    : PROVIDERS.filter((provider) => isPrimaryProviderId(provider.id));

  const hasHiddenProviders = visibleProviders.length < PROVIDERS.length;

  return (
    <div className="w-full">
      <h2 className="mb-4 text-lg font-semibold text-foreground">
        {t('onboarding.chooseProvider')}
      </h2>
      <div className="grid grid-cols-2 gap-2.5 sm:gap-3">
        {visibleProviders.map((provider) => (
          <button
            key={provider.id}
            onClick={() => onSelect(provider.id)}
            className={`flex items-center gap-3 rounded-lg border border-border p-3 text-left transition-colors hover:border-foreground/20 hover:bg-surface-hover active:scale-[0.99] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary sm:p-4 ${
              provider.id === 'other' ? 'col-span-2' : ''
            }`}
          >
            <div className="shrink-0">{PROVIDER_ICONS[provider.id] ?? <OtherProviderIcon size={28} />}</div>
            <div>
              <div className="text-sm font-medium text-foreground">{t(provider.nameKey, provider.nameFallback)}</div>
              <div className="text-xs text-muted-foreground">{t(provider.descriptionKey, provider.descriptionFallback)}</div>
            </div>
          </button>
        ))}

        {onExchange && (
          <button
            onClick={onExchange}
            className="col-span-2 flex items-center gap-3 rounded-lg border border-border p-3 text-left transition-colors hover:border-foreground/20 hover:bg-surface-hover active:scale-[0.99] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary sm:p-4"
          >
            <div className="shrink-0"><OtherProviderIcon size={28} /></div>
            <div>
              <div className="text-sm font-medium text-foreground">{t('exchange.title')}</div>
              <div className="text-xs text-muted-foreground">{t('exchange.pickerBody')}</div>
            </div>
          </button>
        )}

        {hasHiddenProviders && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            onClick={() => setShowAllProviders(true)}
            className="col-span-2 h-auto rounded-lg border border-dashed border-border px-4 py-3 text-muted-foreground hover:bg-surface-hover hover:text-foreground"
            aria-expanded={showAllProviders}
          >
            <ChevronDown size={16} />
            {t('onboarding.moreProviders')}
          </Button>
        )}

        {showAllProviders && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            onClick={() => setShowAllProviders(false)}
            className="col-span-2 h-auto rounded-lg px-4 py-2 text-muted-foreground hover:bg-surface-hover hover:text-foreground"
            aria-expanded={showAllProviders}
          >
            <ChevronUp size={16} />
            {t('onboarding.showFewer')}
          </Button>
        )}
      </div>
    </div>
  );
}
