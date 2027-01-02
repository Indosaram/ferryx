import { useState, useEffect, useRef, useCallback } from 'react';
import { X, AlertTriangle, CheckCircle } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import * as api from '../../api';
import type { Encryption, CreateAccountRequest, AccountResponse, UpdateAccountRequest } from '../../types';
import { Button, Input, Select, Skeleton } from '../ui';
import type { SelectOption } from '../ui';
import { errorToastMessage, useToast } from '../ui/Toast';
import { MicrosoftGraphSwitch } from './MicrosoftGraphSwitch';
import { MAIL_ERROR_CODES, mailErrorCode, mailPlainError } from '../../mail_errors';
import { ErrorNote } from '../../../../components/ui/ErrorNote';
import { errorDetail, type PlainError } from '../../../../lib/userFacingError';
import { MailServerTrustPanel } from '../../../common/mail/mail_server_trust_panel';
import { mailServerKey, useMailServerTrust } from '../../../common/mail/use_mail_server_trust';

const ENCRYPTION_OPTIONS: SelectOption[] = [
  { value: 'Tls', label: 'TLS' },
  { value: 'StartTls', label: 'STARTTLS' },
  { value: 'None', label: 'None' },
];

interface EditAccountModalProps {
  accountId: string;
  isOpen: boolean;
  onClose: () => void;
  onAccountUpdated: () => void;
}

export function EditAccountModal({ accountId, isOpen, onClose, onAccountUpdated }: EditAccountModalProps) {
  const modalRef = useRef<HTMLDivElement>(null);
  const { toast } = useToast();
  const { t } = useTranslation();

  const [loading, setLoading] = useState(true);
  const [original, setOriginal] = useState<AccountResponse | null>(null);

  const [email, setEmail] = useState('');
  const [displayName, setDisplayName] = useState('');
  const [imapHost, setImapHost] = useState('');
  const [imapPort, setImapPort] = useState('993');
  const [imapEncryption, setImapEncryption] = useState<Encryption>('Tls');
  const [smtpHost, setSmtpHost] = useState('');
  const [smtpPort, setSmtpPort] = useState('587');
  const [smtpEncryption, setSmtpEncryption] = useState<Encryption>('StartTls');
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');

  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<boolean | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);

  const trust = useMailServerTrust({
    email,
    servers: { imapHost, imapPortText: imapPort, imapEncryption, smtpHost, smtpPortText: smtpPort, smtpEncryption },
    probe: (request) => api.probeServerCertificate(request),
    savedPin: original?.tls_pin_sha256
      ? {
          key: mailServerKey({
            imapHost: original.imap_host, imapPortText: String(original.imap_port), imapEncryption: original.imap_encryption,
            smtpHost: original.smtp_host, smtpPortText: String(original.smtp_port), smtpEncryption: original.smtp_encryption,
          }),
          fingerprint: original.tls_pin_sha256,
        }
      : undefined,
  });

  const isOAuth = original?.auth_type.startsWith('oauth2') ?? false;
  const isDisabled = saving || testing || loading;

  const loadAccount = useCallback(async () => {
    try {
      setLoading(true);
      setError(null);
      const account = await api.getAccount(accountId);
      setOriginal(account);
      setEmail(account.email);
      setDisplayName(account.display_name);
      setImapHost(account.imap_host);
      setImapPort(String(account.imap_port));
      setImapEncryption(account.imap_encryption);
      setSmtpHost(account.smtp_host);
      setSmtpPort(String(account.smtp_port));
      setSmtpEncryption(account.smtp_encryption);
      setUsername(account.username);
      setPassword('');
    } catch (err) {
      const lead = t('account.loadFailed');
      setError(mailPlainError(err, lead));
      toast('error', errorToastMessage(err, lead));
    } finally {
      setLoading(false);
    }
  }, [accountId, t, toast]);

  useEffect(() => {
    if (isOpen) {
      loadAccount();
    }
  }, [isOpen, loadAccount]);

  useEffect(() => {
    if (isOpen) {
      requestAnimationFrame(() => {
        const firstEl = modalRef.current?.querySelector<HTMLElement>('button, input, select');
        firstEl?.focus();
      });
    }
  }, [isOpen, loading]);

  // A stale success banner must not survive an edit to the tested settings.
  useEffect(() => {
    setTestResult(null);
  }, [email, imapHost, imapPort, imapEncryption, smtpHost, smtpPort, smtpEncryption, username, password]);

  if (!isOpen) return null;

  const imapPortNum = /^\d+$/.test(imapPort.trim()) ? parseInt(imapPort, 10) : NaN;
  const smtpPortNum = /^\d+$/.test(smtpPort.trim()) ? parseInt(smtpPort, 10) : NaN;

  function buildTestRequest(): CreateAccountRequest {
    return {
      email,
      display_name: displayName,
      auth_type: (original?.auth_type ?? 'password') as CreateAccountRequest['auth_type'],
      imap_host: imapHost,
      imap_port: imapPortNum,
      imap_encryption: imapEncryption,
      smtp_host: smtpHost,
      smtp_port: smtpPortNum,
      smtp_encryption: smtpEncryption,
      username: username.trim() || email,
      password: password || undefined,
      tls_pin_sha256: trust.pin,
      ...(original?.protocol === 'pop3' ? { protocol: 'pop3' as const } : {}),
      ...(original?.protocol === 'ews' ? { protocol: 'ews' as const } : {}),
    };
  }

  function buildUpdateRequest(): UpdateAccountRequest {
    if (!original) return { id: accountId };

    const req: UpdateAccountRequest = { id: accountId };
    if (email !== original.email) req.email = email;
    if (displayName !== original.display_name) req.display_name = displayName;
    if (imapHost !== original.imap_host) req.imap_host = imapHost;
    if (imapPortNum !== original.imap_port) req.imap_port = imapPortNum;
    if (imapEncryption !== original.imap_encryption) req.imap_encryption = imapEncryption;
    if (smtpHost !== original.smtp_host) req.smtp_host = smtpHost;
    if (smtpPortNum !== original.smtp_port) req.smtp_port = smtpPortNum;
    if (smtpEncryption !== original.smtp_encryption) req.smtp_encryption = smtpEncryption;
    const loginName = username.trim() || email;
    if (loginName !== original.username) req.username = loginName;
    if (password) req.password = password;
    if (trust.pin && trust.pin !== original.tls_pin_sha256) req.tls_pin_sha256 = trust.pin;
    return req;
  }

  function validateSettings(): string | null {
    if (!email || !imapHost || !smtpHost) return t('account.requiredFields');
    if (!(imapPortNum >= 1 && imapPortNum <= 65535) || !(smtpPortNum >= 1 && smtpPortNum <= 65535)) {
      return t('account.portRange');
    }
    return null;
  }

  async function handleTestConnection() {
    if (trust.blocked) return;
    const validationError = validateSettings();
    if (validationError) {
      setTestResult(null);
      setError(validationError);
      return;
    }
    try {
      setTesting(true);
      setTestResult(null);
      setError(null);
      const result = await api.testConnection(buildTestRequest());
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

  async function handleSave() {
    if (password && trust.blocked) return;
    const validationError = validateSettings();
    if (validationError) {
      setError(validationError);
      return;
    }

    const updateReq = buildUpdateRequest();
    const hasChanges = Object.keys(updateReq).length > 1;
    if (!hasChanges) {
      onClose();
      return;
    }

    try {
      setSaving(true);
      setError(null);
      await api.updateAccount(updateReq);
      toast('success', t('account.updated'));
      onAccountUpdated();
      onClose();
    } catch (err) {
      // A changed IMAP/SMTP server must not reuse the stored secret (B14): ask for the password.
      if (mailErrorCode(err) === MAIL_ERROR_CODES.credentialsRequired) {
        const text = t('account.passwordRequiredForServerChange');
        setError({ text, detail: errorDetail(err) });
        toast('error', errorToastMessage(err, text));
      } else {
        const lead = t('account.updateFailed');
        setError(mailPlainError(err, lead));
        toast('error', errorToastMessage(err, lead));
      }
    } finally {
      setSaving(false);
    }
  }

  function handleKeyDown(e: React.KeyboardEvent) {
    if (e.key === 'Escape') {
      // Close only this dialog, not the settings overlay it may sit in.
      e.preventDefault();
      e.stopPropagation();
      onClose();
      return;
    }
    if (e.key !== 'Tab') return;
    const focusable = modalRef.current?.querySelectorAll<HTMLElement>(
      'input:not([disabled]), select:not([disabled]), button:not([disabled]), [tabindex]:not([tabindex="-1"])'
    );
    if (!focusable || focusable.length === 0) return;
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    }
  }

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm animate-fade-in"
      role="dialog"
      aria-modal="true"
      aria-labelledby="edit-account-title"
      onClick={onClose}
      onKeyDown={handleKeyDown}
    >
      <div
        ref={modalRef}
        onClick={(e) => e.stopPropagation()}
        className="h-full w-full rounded-none bg-background shadow-2xl md:h-auto md:max-h-[90cqh] md:max-w-lg md:rounded-xl animate-scale-in"
      >
        <div className="flex items-center justify-between border-b border-border px-6 py-4">
          <h2 id="edit-account-title" className="text-lg font-semibold text-foreground">
            {t('account.editAccount')}
          </h2>
          <button
            onClick={onClose}
            aria-label={t('common.close')}
            className="mail-pressable flex h-8 w-8 items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            <X size={20} />
          </button>
        </div>

        <div className="max-h-[70cqh] overflow-y-auto p-6">
          {loading ? (
            <div className="space-y-4">
              <Skeleton className="h-9 w-full" />
              <Skeleton className="h-9 w-full" />
              <Skeleton className="h-9 w-3/4" />
              <Skeleton className="h-9 w-full" />
              <Skeleton className="h-9 w-full" />
            </div>
          ) : (
            <div className="space-y-4">
              {original && original.protocol !== 'pop3' && original.protocol !== 'graph'
                && /(office365|outlook)\.com$/i.test(original.imap_host) && (
                <MicrosoftGraphSwitch accountId={accountId} />
              )}
              {isOAuth && (
                <div className="flex items-center gap-2 rounded-lg border border-primary/20 bg-primary/5 px-4 py-3">
                  <span className="rounded bg-primary/10 px-2 py-0.5 text-xs font-medium text-primary">
                    OAuth2
                  </span>
                  <p className="text-xs text-muted-foreground">
                    {t('account.oauthManaged')}
                  </p>
                </div>
              )}

              <Input
                label={t('account.emailAddress')}
                type="email"
                value={email}
                onChange={setEmail}
                disabled={isDisabled}
              />

              <Input
                label={t('account.displayName')}
                value={displayName}
                onChange={setDisplayName}
                disabled={isDisabled}
              />

              <Input
                label={t('account.username')}
                value={username}
                onChange={setUsername}
                disabled={isDisabled}
              />

              {!isOAuth && (
                <Input
                  label={t('account.password')}
                  type="password"
                  value={password}
                  onChange={setPassword}
                  placeholder={t('account.passwordPlaceholder')}
                  disabled={isDisabled}
                />
              )}

              {original?.protocol === 'ews' ? (
                // EWS reads and sends through one service address.
                <Input
                  label={t('exchange.server')}
                  value={imapHost}
                  onChange={(value) => { setImapHost(value); setSmtpHost(value); }}
                  disabled={isDisabled}
                />
              ) : (
              <>
              <div>
                <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground mb-2">
                  {t(original?.protocol === 'pop3' ? 'account.pop3Incoming' : 'account.imapIncoming')}
                </h3>
                <div className="grid grid-cols-3 gap-3">
                  <div className="col-span-3">
                    <Input
                      label={t('account.host')}
                      value={imapHost}
                      onChange={setImapHost}
                      disabled={isDisabled}
                    />
                  </div>
                  <div>
                    <Input
                      label={t('account.port')}
                      type="number"
                      value={imapPort}
                      onChange={setImapPort}
                      disabled={isDisabled}
                    />
                  </div>
                  <div className="col-span-2">
                    <Select
                      label={t('account.encryption')}
                      value={imapEncryption}
                      onChange={(v) => setImapEncryption(v as Encryption)}
                      options={ENCRYPTION_OPTIONS
                        .filter((option) => original?.protocol !== 'pop3' || option.value !== 'None')
                        .map((option) => option.value === "None" ? { ...option, label: t("account.encryptionNone") } : option)}
                      disabled={isDisabled}
                    />
                  </div>
                </div>
              </div>

              <div>
                <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground mb-2">
                  {t('account.smtpOutgoing')}
                </h3>
                <div className="grid grid-cols-3 gap-3">
                  <div className="col-span-3">
                    <Input
                      label={t('account.host')}
                      value={smtpHost}
                      onChange={setSmtpHost}
                      disabled={isDisabled}
                    />
                  </div>
                  <div>
                    <Input
                      label={t('account.port')}
                      type="number"
                      value={smtpPort}
                      onChange={setSmtpPort}
                      disabled={isDisabled}
                    />
                  </div>
                  <div className="col-span-2">
                    <Select
                      label={t('account.encryption')}
                      value={smtpEncryption}
                      onChange={(v) => setSmtpEncryption(v as Encryption)}
                      options={ENCRYPTION_OPTIONS.map((option) => option.value === "None" ? { ...option, label: t("account.encryptionNone") } : option)}
                      disabled={isDisabled}
                    />
                  </div>
                </div>
              </div>
              </>
              )}

              {error && (
                <div className="flex items-start gap-2 rounded-lg border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-destructive">
                  <AlertTriangle size={16} className="mt-0.5 shrink-0" />
                  <ErrorNote error={error} className="text-sm" />
                </div>
              )}

              <MailServerTrustPanel
                trust={trust}
                copy={(key, fallback, values) => t(key, { ...values, defaultValue: fallback })}
              />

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
                  disabled={isDisabled || trust.blocked || !email || !imapHost}
                  loading={testing}
                >
                  {t('account.testConnection')}
                </Button>
                <div className="flex-1" />
                <Button
                  variant="primary"
                  onClick={handleSave}
                  disabled={isDisabled || (password !== '' && trust.blocked)}
                  loading={saving}
                >
                  {t('common.save')}
                </Button>
              </div>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
