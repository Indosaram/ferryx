import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ArrowLeft, ChevronDown, ChevronRight, AlertTriangle, CheckCircle, Info } from 'lucide-react';
import * as api from '../../../api';
import type { Encryption, CreateAccountRequest, IncomingProtocol } from '../../../types';
import { IncomingProtocolFields } from './IncomingProtocolFields';
import { Button } from '../../ui';
import { Input } from '../../ui';
import { Select } from '../../ui';
import type { SelectOption } from '../../ui';
import { errorToastMessage, useToast } from '../../ui/Toast';
import { trackEvent } from '../../../utils/analytics';
import { isMobile } from '../../../utils/platform';
import { mailErrorCode, mailPlainError } from '../../../mail_errors';
import { ErrorNote } from '../../../../../components/ui/ErrorNote';
import { type PlainError } from '../../../../../lib/userFacingError';

import {
  isProtonUnsupportedOnPhone,
  PROVIDER_SETUP_GUIDES,
  type ProviderId,
} from '../../../../common/mail/mail_onboarding_config';
import { MailServerTrustPanel } from '../../../../common/mail/mail_server_trust_panel';
import { useMailServerTrust } from '../../../../common/mail/use_mail_server_trust';

const ENCRYPTION_OPTIONS: SelectOption[] = [
  { value: 'Tls', label: 'TLS' },
  { value: 'StartTls', label: 'STARTTLS' },
  { value: 'None', label: 'None' },
];

function parsePort(value: string): number {
  return /^\d+$/.test(value.trim()) ? parseInt(value, 10) : NaN;
}

interface CredentialsStepProps {
  providerHint: ProviderId | null;
  onSuccess: (accountId: string) => void;
  onBack: () => void;
}

export function CredentialsStep({ providerHint, onSuccess, onBack }: CredentialsStepProps) {
  const { toast } = useToast();
  const { t } = useTranslation();

  const [email, setEmail] = useState('');
  const [username, setUsername] = useState('');
  const [usernameTouched, setUsernameTouched] = useState(false);
  const [displayName, setDisplayName] = useState('');
  const [password, setPassword] = useState('');
  const [imapHost, setImapHost] = useState('');
  const [smtpHost, setSmtpHost] = useState('');
  const [imapPort, setImapPort] = useState('993');
  const [smtpPort, setSmtpPort] = useState('587');
  const [imapEncryption, setImapEncryption] = useState<Encryption>('Tls');
  const [smtpEncryption, setSmtpEncryption] = useState<Encryption>('StartTls');
  const [showAdvanced, setShowAdvanced] = useState(providerHint === 'other');
  const [serverTouched, setServerTouched] = useState(false);
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<boolean | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [protocol, setProtocol] = useState<IncomingProtocol>('imap');
  const [deleteAfterDownload, setDeleteAfterDownload] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);

  const isDisabled = submitting || testing;
  const protonUnsupportedOnPhone = isProtonUnsupportedOnPhone(providerHint, email, isMobile());
  const setupGuide = providerHint && !protonUnsupportedOnPhone ? PROVIDER_SETUP_GUIDES[providerHint] : undefined;

  // Any edit invalidates the previous connection test result.
  function edit<T>(setter: (v: T) => void) {
    return (v: T) => { setter(v); setTestResult(null); };
  }

  const trust = useMailServerTrust({
    email,
    provider: providerHint,
    servers: { imapHost, imapPortText: imapPort, imapEncryption, smtpHost, smtpPortText: smtpPort, smtpEncryption },
    serverTouched,
    probe: (request) => api.probeServerCertificate(request),
    discover: (address) => api.discoverMailSettings(address),
    apply: (config, login) => {
      setImapHost(config?.imapHost ?? '');
      setImapPort(String(config?.imapPort ?? 993));
      setImapEncryption(config?.imapEncryption ?? 'Tls');
      setSmtpHost(config?.smtpHost ?? '');
      setSmtpPort(String(config?.smtpPort ?? 587));
      setSmtpEncryption(config?.smtpEncryption ?? 'StartTls');
      if (login && !usernameTouched) setUsername(login);
      setTestResult(null);
    },
  });
  const advancedOpen = showAdvanced || trust.discovery?.status === 'manual';

  function touchServers() {
    trust.onServersTouched();
    setServerTouched(true);
    setTestResult(null);
  }

  function handleEmailBlur() {
    if (!email.includes('@')) return;
    // Discovery and presets name IMAP servers, so they never fill in a POP3 one.
    if (serverTouched) return;
    if (protocol === 'imap') trust.onEmailBlur();
    if (!displayName) {
      const name = email.split('@')[0];
      setDisplayName(name.charAt(0).toUpperCase() + name.slice(1));
    }
  }

  function changeProtocol(next: IncomingProtocol) {
    setProtocol(next);
    setImapHost('');
    setImapPort(next === 'pop3' ? '995' : '993');
    setImapEncryption('Tls');
    setShowAdvanced(true);
    touchServers();
  }

  function buildRequest(): CreateAccountRequest {
    return {
      email,
      display_name: displayName,
      auth_type: 'password',
      imap_host: imapHost,
      imap_port: parsePort(imapPort),
      imap_encryption: imapEncryption,
      smtp_host: smtpHost,
      smtp_port: parsePort(smtpPort),
      smtp_encryption: smtpEncryption,
      username: username.trim() || email,
      password: password || undefined,
      tls_pin_sha256: trust.pin,
      ...(protocol === 'pop3' ? { protocol, pop3_delete_after_download: deleteAfterDownload } : {}),
    };
  }

  function validateServerSettings(): string | null {
    if (!imapHost || !smtpHost) return t('account.requiredFields');
    const ports = [parsePort(imapPort), parsePort(smtpPort)];
    if (ports.some((p) => !(p >= 1 && p <= 65535))) return t('account.portRange');
    return null;
  }

  async function handleTestConnection() {
    if (trust.blocked) return;
    const validationError = validateServerSettings();
    if (validationError) {
      setTestResult(null);
      setError(validationError);
      return;
    }
    try {
      setTesting(true);
      setTestResult(null);
      setError(null);
      const result = await api.testConnection(buildRequest());
      setTestResult(result);
    } catch (err) {
      setTestResult(false);
      if (trust.noteFailure(`${mailErrorCode(err)} ${err instanceof Error ? err.message : ''}`)) return;
      const lead = t('account.testFailed');
      setError(mailPlainError(err, lead));
      toast('error', errorToastMessage(err, lead));
    } finally {
      setTesting(false);
    }
  }

  async function handleSubmit() {
    if (trust.blocked) return;
    const emailRegex = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;
    if (!emailRegex.test(email)) { setError(t('onboarding.invalidEmail')); return; }
    if (!password) { setError(t('account.requiredFields')); return; }
    const validationError = validateServerSettings();
    if (validationError) { setError(validationError); return; }
    try {
      setSubmitting(true);
      setError(null);
      const account = await api.createAccount(buildRequest());
      trackEvent('Account Added', { provider: providerHint ?? 'manual' });
      try {
        await api.syncFolders(account.id);
      } catch (syncErr) {
        toast('error', errorToastMessage(syncErr, t("account.folderSyncFailedAfterCreate")));
      }
      onSuccess(account.id);
    } catch (err) {
      if (trust.noteFailure(`${mailErrorCode(err)} ${err instanceof Error ? err.message : ''}`)) return;
      const lead = t('onboarding.addFailed');
      setError(mailPlainError(err, lead));
      toast('error', errorToastMessage(err, lead));
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <div>
      <button onClick={onBack} className="-ml-2 mb-6 flex h-9 items-center gap-1.5 rounded-lg px-2 text-sm text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">
        <ArrowLeft size={16} />
        {t('onboarding.back')}
      </button>

      <h2 className="text-lg font-semibold text-foreground mb-4">{t('onboarding.credentialsTitle')}</h2>

      {setupGuide && (
        <div className="mb-4 rounded-lg border border-primary/20 bg-primary/5 px-4 py-3">
          <div className="flex items-center gap-2 mb-2">
            <Info size={16} className="text-primary shrink-0" />
            <p className="text-sm font-medium text-foreground">{t(setupGuide.titleKey, setupGuide.titleFallback)}</p>
          </div>
          <ol className="ml-6 list-decimal space-y-1">
            {setupGuide.steps.map(([key, fallback]) => (
              <li key={key} className="text-xs text-muted-foreground">{t(key, fallback)}</li>
            ))}
          </ol>
        </div>
      )}

      {protonUnsupportedOnPhone && (
        <div role="alert" className="mb-4 flex items-center gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-4 py-3 text-xs text-foreground">
          <AlertTriangle size={16} className="shrink-0 text-amber-500" />
          <span>{t('onboarding.protonPhoneUnsupported', 'Proton Mail requires Proton Mail Bridge running on a desktop computer and is not supported directly on phones.')}</span>
        </div>
      )}

      <div className="space-y-4">
        <Input
          label={t('account.emailAddress')}
          type="email"
          value={email}
          onChange={(v) => {
            setEmail(v);
            if (!usernameTouched) setUsername(v);
            setTestResult(null);
          }}
          onBlur={handleEmailBlur}
          placeholder={t('onboarding.emailPlaceholder')}
        />

        <Input
          label={t('account.username', 'Username')}
          value={username}
          onChange={(v) => {
            setUsername(v);
            setUsernameTouched(true);
            setTestResult(null);
          }}
          placeholder={t('onboarding.usernamePlaceholder', 'Same as email address')}
          autoCapitalize="none"
          autoCorrect="off"
          spellCheck={false}
        />

        <Input label={t('account.displayName')} value={displayName} onChange={setDisplayName} placeholder={t('onboarding.displayNamePlaceholder')} />
        <Input label={t('account.password')} value={password} onChange={edit(setPassword)} placeholder={t('onboarding.passwordPlaceholder')} type="password" />

        <IncomingProtocolFields
          protocol={protocol}
          onProtocolChange={changeProtocol}
          deleteAfterDownload={deleteAfterDownload}
          onDeleteAfterDownloadChange={setDeleteAfterDownload}
        />

        <button
          onClick={() => setShowAdvanced(!advancedOpen)}
          className="flex items-center gap-2 text-sm text-muted-foreground hover:text-foreground transition-colors mt-2"
        >
          {advancedOpen ? <ChevronDown size={16} /> : <ChevronRight size={16} />}
          {t('onboarding.advancedSettings')}
        </button>

        {advancedOpen && (
          <div className="space-y-4 mt-4">
            <div>
              <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground mb-2">{t(protocol === 'pop3' ? 'account.pop3Incoming' : 'account.imapIncoming')}</h3>
              <div className="grid grid-cols-3 gap-3">
                <div className="col-span-3">
                  <Input label={t('account.host')} value={imapHost} onChange={(v) => { setImapHost(v); touchServers(); }} placeholder={t('onboarding.imapHostPlaceholder')} />
                </div>
                <div>
                  <Input
                    label={t('account.port')}
                    type="number"
                    value={imapPort}
                    onChange={(v) => { setImapPort(v); touchServers(); }}
                  />
                </div>
                <div className="col-span-2">
                  <Select
                    label={t('account.encryption')}
                    value={imapEncryption}
                    onChange={(v) => { setImapEncryption(v as Encryption); touchServers(); }}
                    options={ENCRYPTION_OPTIONS
                      .filter((option) => protocol === 'imap' || option.value !== 'None')
                      .map((option) => option.value === "None" ? { ...option, label: t("account.encryptionNone") } : option)}
                  />
                </div>
              </div>
            </div>

            <div>
              <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground mb-2">{t('account.smtpOutgoing')}</h3>
              <div className="grid grid-cols-3 gap-3">
                <div className="col-span-3">
                  <Input label={t('account.host')} value={smtpHost} onChange={(v) => { setSmtpHost(v); touchServers(); }} placeholder={t('onboarding.smtpHostPlaceholder')} />
                </div>
                <div>
                  <Input
                    label={t('account.port')}
                    type="number"
                    value={smtpPort}
                    onChange={(v) => { setSmtpPort(v); touchServers(); }}
                  />
                </div>
                <div className="col-span-2">
                  <Select
                    label={t('account.encryption')}
                    value={smtpEncryption}
                    onChange={(v) => { setSmtpEncryption(v as Encryption); touchServers(); }}
                    options={ENCRYPTION_OPTIONS.map((option) => option.value === "None" ? { ...option, label: t("account.encryptionNone") } : option)}
                  />
                </div>
              </div>
            </div>
          </div>
        )}

        {error && (
          <div className="flex items-start gap-2 rounded-lg border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-destructive">
            <AlertTriangle size={16} className="mt-0.5 shrink-0" />
            <ErrorNote error={error} className="text-sm" />
          </div>
        )}

        {!protonUnsupportedOnPhone && (
          <MailServerTrustPanel
            trust={trust}
            copy={(key, fallback, values) => t(key, { ...values, defaultValue: fallback })}
          />
        )}

        {testResult === true && (
          <div className="flex items-center gap-2 text-sm text-status-success-on bg-status-success/10 border border-status-success/30 rounded-lg px-3 py-2">
            <CheckCircle size={16} />
            {t('account.connectionSuccess')}
          </div>
        )}

        {testResult === false && !error && (
          <div role="alert" className="flex items-center gap-2 text-sm text-destructive bg-destructive/10 border border-destructive/30 rounded-lg px-3 py-2">
            <AlertTriangle size={16} />
            {t('onboarding.testFailed')}
          </div>
        )}

        <div className="flex items-center gap-3 mt-6">
          <Button
            variant="secondary"
            onClick={handleTestConnection}
            disabled={protonUnsupportedOnPhone || trust.blocked || isDisabled || !email || !password || !imapHost}
            loading={testing}
          >
            {t('account.testConnection')}
          </Button>
          <div className="flex-1" />
          <Button
            variant="primary"
            onClick={handleSubmit}
            disabled={protonUnsupportedOnPhone || trust.blocked || isDisabled || !email || !password || !imapHost || !smtpHost}
            loading={submitting}
          >
            {t('account.addAccount')}
          </Button>
        </div>
      </div>
    </div>
  );
}
