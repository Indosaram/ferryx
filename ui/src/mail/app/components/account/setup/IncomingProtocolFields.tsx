import { useTranslation } from 'react-i18next';
import { Select } from '../../ui';
import type { IncomingProtocol } from '../../../types';

interface IncomingProtocolFieldsProps {
  protocol: IncomingProtocol;
  onProtocolChange: (protocol: IncomingProtocol) => void;
  deleteAfterDownload: boolean;
  onDeleteAfterDownloadChange: (value: boolean) => void;
}

/** IMAP or POP3, and for POP3 what it cannot do and whether mail stays on the server. */
export function IncomingProtocolFields({
  protocol,
  onProtocolChange,
  deleteAfterDownload,
  onDeleteAfterDownloadChange,
}: IncomingProtocolFieldsProps) {
  const { t } = useTranslation();
  return (
    <div className="space-y-2">
      <Select
        label={t('onboarding.protocol')}
        value={protocol}
        onChange={(value) => onProtocolChange(value as IncomingProtocol)}
        options={[
          { value: 'imap', label: 'IMAP' },
          { value: 'pop3', label: 'POP3' },
        ]}
      />
      {protocol === 'pop3' && (
        <>
          <p role="note" className="text-xs text-muted-foreground">{t('onboarding.pop3Limits')}</p>
          <label className="flex items-start gap-2 text-sm text-foreground">
            <input
              type="checkbox"
              className="mt-0.5 size-4 accent-primary"
              checked={deleteAfterDownload}
              onChange={(event) => onDeleteAfterDownloadChange(event.currentTarget.checked)}
            />
            <span>
              {t('onboarding.pop3DeleteAfterDownload')}
              <span className="block text-xs text-muted-foreground">{t('onboarding.pop3DeleteAfterDownloadHint')}</span>
            </span>
          </label>
        </>
      )}
    </div>
  );
}
