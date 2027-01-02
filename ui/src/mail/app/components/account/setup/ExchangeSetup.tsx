import { useState } from 'react';
import { ArrowLeft, CheckCircle, AlertTriangle } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import * as api from '../../../api';
import type { CreateAccountRequest } from '../../../types';
import { Button, Input } from '../../ui';
import { ErrorNote } from '../../../../../components/ui/ErrorNote';
import { mailPlainError } from '../../../mail_errors';
import { type PlainError } from '../../../../../lib/userFacingError';
import { tr } from '../../../i18n/language';

interface ExchangeSetupProps {
  onSuccess: (accountId: string) => void;
  onBack: () => void;
}

/** What the next search would send the password to; the user confirms it first. */
interface Confirmation {
  email: string;
  url?: string;
  /** Redirects followed so far; the server side refuses a fourth. */
  redirects?: number;
}

function autodiscoverAddresses(email: string): string[] {
  const domain = email.slice(email.lastIndexOf('@') + 1).trim().toLowerCase();
  return [`autodiscover.${domain}`, domain];
}

/** An on-premises Exchange mailbox over EWS, signed in with NTLM or Basic. */
export function ExchangeSetup({ onSuccess, onBack }: ExchangeSetupProps) {
  const { t } = useTranslation();
  const [email, setEmail] = useState('');
  const [username, setUsername] = useState('');
  const [displayName, setDisplayName] = useState('');
  const [password, setPassword] = useState('');
  const [server, setServer] = useState('');
  const [confirmation, setConfirmation] = useState<Confirmation | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);
  const [tested, setTested] = useState(false);

  const hasCredentials = /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email) && password !== '';

  // Any edit invalidates the earlier test and the pending confirmation.
  function edit(setter: (value: string) => void) {
    return (value: string) => {
      setter(value);
      setTested(false);
      setConfirmation(null);
      setError(null);
    };
  }

  function buildRequest(): CreateAccountRequest {
    const address = server.trim();
    return {
      email,
      display_name: displayName.trim() || email.split('@')[0],
      auth_type: 'password',
      protocol: 'ews',
      // EWS reads and sends through one service address.
      imap_host: address,
      imap_port: 443,
      imap_encryption: 'Tls',
      smtp_host: address,
      smtp_port: 443,
      smtp_encryption: 'Tls',
      username: username.trim() || email,
      password,
    };
  }

  async function run(action: () => Promise<void>, fallbackLead = t('account.testFailed')) {
    setBusy(true);
    setError(null);
    try {
      await action();
    } catch (err) {
      setError(mailPlainError(err, fallbackLead));
    } finally {
      setBusy(false);
    }
  }

  function discover({ email: asked, url, redirects = 0 }: Confirmation) {
    setConfirmation(null);
    return run(async () => {
      const result = await api.discoverExchange({
        email: asked,
        username: username.trim() || email,
        password,
        ...(url ? { url } : {}),
        ...(redirects ? { redirects } : {}),
      });
      if (result.status === 'found') {
        setServer(result.url);
        setTested(false);
      } else if (result.status === 'redirect') {
        setConfirmation({
          email: result.email ?? asked,
          redirects: redirects + 1,
          ...(result.url ? { url: result.url } : {}),
        });
      } else {
        setError({
          text: tr('No server was found. Enter its address instead.', '서버를 찾지 못했습니다. 주소를 직접 입력하세요.'),
          detail: result.reason?.trim() || null,
        });
      }
    }, tr("Couldn't find the Exchange server.", 'Exchange 서버를 찾지 못했습니다.'));
  }

  function test() {
    return run(async () => {
      setTested(await api.testConnection(buildRequest()));
    });
  }

  function add() {
    return run(async () => {
      // Checked first, so a wrong password or address does not create an account.
      if (!(await api.testConnection(buildRequest()))) {
        setError(t('account.testFailed'));
        return;
      }
      const account = await api.createAccount(buildRequest());
      onSuccess(account.id);
    }, t('onboarding.addFailed'));
  }

  const ready = hasCredentials && server.trim() !== '' && !busy;

  return (
    <div className="space-y-4">
      <div>
        <h2 className="text-lg font-semibold text-foreground">{t('exchange.title')}</h2>
        <p className="mt-1 text-xs text-muted-foreground">{t('exchange.description')}</p>
      </div>
      <Input label={t('account.emailAddress')} type="email" value={email} onChange={edit(setEmail)} disabled={busy} />
      <Input label={t('account.displayName')} value={displayName} onChange={edit(setDisplayName)} disabled={busy} />
      <Input label={t('exchange.username')} value={username} onChange={edit(setUsername)} placeholder="DOMAIN\\user" disabled={busy} />
      <Input label={t('account.password')} type="password" value={password} onChange={edit(setPassword)} disabled={busy} />
      <Input label={t('exchange.server')} value={server} onChange={edit(setServer)} placeholder="mail.example.com" disabled={busy} />

      <Button
        type="button"
        variant="ghost"
        size="sm"
        disabled={!hasCredentials || busy}
        onClick={() => setConfirmation({ email })}
      >
        {t('exchange.find')}
      </Button>

      {confirmation && (
        <div role="group" aria-label={t('exchange.confirmTitle')} className="space-y-2 rounded-lg border border-border p-3 text-sm">
          <p className="text-foreground">{t('exchange.confirmTitle')}</p>
          <ul className="list-disc pl-5 text-xs text-muted-foreground">
            {(confirmation.url ? [confirmation.url] : autodiscoverAddresses(confirmation.email)).map((address) => (
              <li key={address} className="break-all">{address}</li>
            ))}
          </ul>
          <Button type="button" variant="secondary" size="sm" disabled={busy} onClick={() => { void discover(confirmation); }}>
            {t('exchange.confirm')}
          </Button>
        </div>
      )}

      {error && (
        <div className="flex items-start gap-2 rounded-lg border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-destructive">
          <AlertTriangle size={16} className="mt-0.5 shrink-0" />
          <ErrorNote error={error} className="text-sm" />
        </div>
      )}
      {tested && (
        <div role="status" className="flex items-center gap-2 rounded-lg border border-status-success/30 bg-status-success/10 px-3 py-2 text-sm text-status-success-on">
          <CheckCircle size={16} />
          {t('account.connectionSuccess')}
        </div>
      )}

      <div className="flex items-center gap-3">
        <Button type="button" variant="ghost" onClick={onBack} disabled={busy}>
          <ArrowLeft size={16} />
          {t('exchange.back')}
        </Button>
        <div className="flex-1" />
        <Button type="button" variant="secondary" disabled={!ready} onClick={() => { void test(); }}>
          {t('account.testConnection')}
        </Button>
        <Button type="button" variant="primary" disabled={!ready} loading={busy} onClick={() => { void add(); }}>
          {t('exchange.add')}
        </Button>
      </div>
    </div>
  );
}
