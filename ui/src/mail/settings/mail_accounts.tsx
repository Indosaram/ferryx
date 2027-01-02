// Copyright 2026 Maho Browser. All rights reserved.

// allow: SIZE_OK — one cohesive settings section (the Mail accounts pane: list,
// add via OAuth/IMAP, remove, reconnect). Sibling panes live as 200-500 LOC
// blocks inside domain_panes.tsx; this standalone file is already the more
// modular split and maps 1:1 to a single contentKind='mail' responsibility.

import {useCallback, useEffect, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';
import { useConfirm } from '../app/components/ui/ConfirmDialog';
import {
  ArrowDown,
  ArrowLeft,
  ArrowUp,
  Check,
  Cloud,
  Loader2,
  ChevronDown,
  ChevronRight,
  Mail,
  Pencil,
  Plus,
  RefreshCw,
  Server,
  Trash2,
} from 'lucide-react';

import {Alert, AlertDescription} from '../common/ui/alert';
import {ErrorNote} from '../../components/ui/ErrorNote';
import {errorDetail, type PlainError} from '../../lib/userFacingError';
import {mailPlainError} from '../app/mail_errors';
import {tr} from '../app/i18n/language';
import {Button} from '../common/ui/button';
import {Input} from '../common/ui/input';
import {Select, SelectContent, SelectItem, SelectTrigger, SelectValue} from '../common/ui/select';
import {cn} from '../common/lib/utils';
import {EditAccountModal} from '../app/components/account/EditAccountModal';
import type {PaneDefinition} from './models';
import type {MailSettingsHandler} from './store';
import {PaneShell, SectionCard} from './shell';
import {DefaultMailApp} from './mail_default_app';
import {IncomingProtocolFields} from '../app/components/account/setup/IncomingProtocolFields';
import {ExchangeSetup} from '../app/components/account/setup/ExchangeSetup';
import type {IncomingProtocol} from '../app/types';
import {localizedOAuthError} from '../app/utils/oauthErrors';
import {useMailHost} from '../app/pane_scope';
import {MailServerTrustPanel} from '../common/mail/mail_server_trust_panel';
import {useMailServerTrust} from '../common/mail/use_mail_server_trust';
import {classifyMailSettingsFailure, createMailSettingsContentState, mailSettingsFailureKey, type MailSettingsState} from './mail_settings_state';
import type {MahoSettingsStore} from './store';
import {
  ACCOUNT_COLOR_NAMES,
  ACCOUNT_PALETTE,
  displayFor,
  inkOn,
  loadAccountDisplay,
  orderAccounts,
  setAccountAiAccess,
  setAccountAlias,
  setAccountColor,
  setAccountOrder,
  useAccountDisplay,
} from '../app/account_display';

// The connected-account rows Settings manages. `id` and `email` are the only
// fields the mail helper guarantees; the rest enrich the management view when
// present and are parsed defensively.
interface MailAccount {
  readonly id: string;
  readonly email: string;
  readonly displayName: string;
  readonly provider: string;
  readonly status: string;
}

type View = 'list' | 'picker' | 'oauth' | 'imap' | 'exchange';
type OAuthProvider = 'gmail' | 'outlook';
type Encryption = 'Tls' | 'StartTls' | 'None';
const ENCRYPTIONS: readonly Encryption[] = ['Tls', 'StartTls', 'None'];
/** POP3 sign-in is refused without encryption. */
const ENCRYPTED: readonly Encryption[] = ['Tls', 'StartTls'];

function parsePort(text: string): number | null {
  const port = /^\d+$/.test(text.trim()) ? Number.parseInt(text, 10) : Number.NaN;
  return port >= 1 && port <= 65535 ? port : null;
}

/** The SMTP host a provider usually pairs with `imapHost`, used while the SMTP field is left empty. */
function guessSmtpHost(imapHost: string): string {
  return imapHost.replace(/^(imap|pop|pop3)\./, 'smtp.');
}
type Feedback =
  | {readonly kind: 'error'; readonly error: PlainError | string}
  | {readonly kind: 'success'; readonly message: string}
  | null;


const ADD_OPTIONS = [
  {view: 'oauth', provider: 'gmail', title: 'Gmail', bodyKey: 'mailSettings.accounts.addGmailBody', icon: Mail},
  {view: 'oauth', provider: 'outlook', title: 'Outlook', bodyKey: 'mailSettings.accounts.addOutlookBody', icon: Cloud},
  {view: 'imap', title: 'IMAP / other', titleKey: 'mailSettings.accounts.addImapTitle', bodyKey: 'mailSettings.accounts.addImapBody', icon: Server},
  {view: 'exchange', title: 'Exchange', titleKey: 'exchange.title', bodyKey: 'exchange.pickerBody', icon: Server},
] as const;

function parseMailAccounts(resultJson: string): MailAccount[] | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(resultJson);
  } catch {
    return null;
  }
  if (!Array.isArray(parsed)) {
    return null;
  }
  const accounts: MailAccount[] = [];
  for (const value of parsed) {
    if (typeof value !== 'object' || value === null ||
        !('id' in value) || typeof value.id !== 'string' ||
        !('email' in value) || typeof value.email !== 'string') {
      return null;
    }
    const record = value as Record<string, unknown>;
    accounts.push({
      id: record.id as string,
      email: record.email as string,
      displayName: typeof record.display_name === 'string' ? record.display_name : '',
      provider: typeof record.provider === 'string' ? record.provider : '',
      status: typeof record.status === 'string' ? record.status : '',
    });
  }
  return accounts;
}

interface OAuthStartResponse {
  /** Null when the transport already opened the consent page itself (the desktop app does). */
  readonly authUrl: string | null;
  readonly state: string | null;
}

function parseOAuthStartResponse(resultJson: string): OAuthStartResponse | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(resultJson);
  } catch (error) {
    if (error instanceof SyntaxError) {
      return null;
    }
    throw error;
  }
  if (typeof parsed !== 'object' || parsed === null) {
    return null;
  }
  const state = 'state' in parsed && typeof parsed.state === 'string' && parsed.state
    ? parsed.state
    : null;
  if (!('auth_url' in parsed) || parsed.auth_url === undefined) {
    return state === null ? null : {authUrl: null, state};
  }
  const authUrl = typeof parsed.auth_url === 'string' ? parseHttpsUrl(parsed.auth_url) : null;
  return authUrl === null ? null : {authUrl, state};
}

function parseHttpsUrl(candidate: string): string | null {
  try {
    const url = new URL(candidate);
    return url.protocol === 'https:' ? url.href : null;
  } catch (error) {
    if (error instanceof TypeError) {
      return null;
    }
    throw error;
  }
}

export function MailAccountsPane(
    {pane, store}: {pane: PaneDefinition; store: MahoSettingsStore}) {
  const {t} = useTranslation();
  const confirm = useConfirm();
  const handler: MailSettingsHandler = store.getHandler();
  // Registering a default mail app exists only in the desktop app, not on phone or web.
  const host = useMailHost();
  const desktopApp = (host === 'desktop-mode' || host === 'desktop-split') && '__TAURI_INTERNALS__' in window;
  const mountedRef = useRef(true);
  const [accounts, setAccounts] = useState<MailAccount[]>([]);
  const [modelState, setModelState] = useState<MailSettingsState<MailAccount[]>>({status: 'loading'});
  const [view, setView] = useState<View>('list');
  const [oauthProvider, setOAuthProvider] = useState<OAuthProvider>('gmail');
  const [busy, setBusy] = useState(false);
  const [feedback, setFeedback] = useState<Feedback>(null);
  const [email, setEmail] = useState('');
  const [password, setPassword] = useState('');
  const [imapHost, setImapHost] = useState('');
  const [smtpHost, setSmtpHost] = useState('');
  const [imapPort, setImapPort] = useState('993');
  const [smtpPort, setSmtpPort] = useState('587');
  const [imapEncryption, setImapEncryption] = useState<Encryption>('Tls');
  const [smtpEncryption, setSmtpEncryption] = useState<Encryption>('StartTls');
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [protocol, setProtocol] = useState<IncomingProtocol>('imap');
  const [deleteAfterDownload, setDeleteAfterDownload] = useState(false);
  const trust = useMailServerTrust({
    email,
    servers: {imapHost, imapPortText: imapPort, imapEncryption, smtpHost: smtpHost.trim() || guessSmtpHost(imapHost.trim()), smtpPortText: smtpPort, smtpEncryption},
    probe: async (request) => {
      const {ok, resultJson} = await handler.mailProbeServerCertificate(JSON.stringify(request));
      if (!ok) throw new Error(resultJson);
      return JSON.parse(resultJson);
    },
  });
  const [editingAccountId, setEditingAccountId] = useState<string | null>(null);
  const hasLoadedRef = useRef(false);
  const viewRef = useRef<View>(view);
  viewRef.current = view;
  const preOAuthIds = useRef<ReadonlySet<string>>(new Set());
  const activeOAuthState = useRef<string | null>(null);
  const oauthAttempt = useRef(0);
  const accountDisplay = useAccountDisplay();
  const accountIds = accounts.map(account => account.id);
  const orderedAccounts = orderAccounts(accountIds, accountDisplay)
      .map(id => accounts.find(account => account.id === id))
      .filter((account): account is MailAccount => account !== undefined);

  useEffect(() => {
    // StrictMode mounts, unmounts and mounts again; a ref set false by the first cleanup must come back.
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    loadAccountDisplay().catch((error: unknown) => {
      if (mountedRef.current) {
        setFeedback({kind: 'error', error: mailPlainError(error, tr("Couldn't load account colors.", '계정 색상을 불러오지 못했습니다.'))});
      }
    });
  }, []);

  const runDisplayChange = (change: Promise<void>) => {
    change.catch((error: unknown) => {
      if (mountedRef.current) {
        setFeedback({kind: 'error', error: mailPlainError(error, tr("Couldn't save account display settings.", '계정 표시 설정을 저장하지 못했습니다.'))});
      }
    });
  };

  const moveAccount = (index: number, step: -1 | 1) => {
    const ids = orderedAccounts.map(account => account.id);
    const target = index + step;
    if (target < 0 || target >= ids.length) return;
    [ids[index], ids[target]] = [ids[target], ids[index]];
    runDisplayChange(setAccountOrder(ids));
  };

  const loadAccounts = useCallback(async (): Promise<MailAccount[] | null> => {
    // Only the first load shows the loading row; focus and change events refresh in place.
    if (!hasLoadedRef.current) setModelState({status: 'loading'});
    try {
      const {ok, resultJson, error} = await handler.mailListAccounts();
      if (!mountedRef.current) {
        return null;
      }
      if (!ok) {
        setModelState(classifyMailSettingsFailure(error, t('mailSettings.accounts.loadFailed'), t('mailSettings.common.serviceUnavailable')));
        return null;
      }
      const parsed = parseMailAccounts(resultJson);
      if (parsed === null) {
        setModelState({status: 'error', message: t('mailSettings.accounts.invalidData')});
        return null;
      }
      hasLoadedRef.current = true;
      setAccounts(parsed);
      setModelState(createMailSettingsContentState(parsed));

      if (viewRef.current === 'oauth' && activeOAuthState.current) {
        const connected = parsed.some(account => !preOAuthIds.current.has(account.id));
        if (connected) {
          activeOAuthState.current = null;
          setFeedback({kind: 'success', message: t('mailSettings.accounts.connected')});
          setView('list');
        }
      }
      return parsed;
    } catch {
      if (mountedRef.current) {
        setModelState({status: 'error', message: t('mailSettings.accounts.loadFailed')});
      }
      return null;
    }
  }, [handler, t]);

  useEffect(() => {
    void loadAccounts();
  }, [loadAccounts]);

  // Settings CallbackRouter for accounts mutated event
  useEffect(() => {
    const router = store.getCallbackRouter();
    const listenerId = router.onMailAccountsChanged.addListener(() => {
      void loadAccounts();
    });
    return () => {
      router.removeListener(listenerId);
    };
  }, [store, loadAccounts]);

  // Focus/visibility reconciliation
  useEffect(() => {
    const handleVisibilityOrFocus = () => {
      if (document.visibilityState === 'visible' || document.hasFocus()) {
        void loadAccounts();
      }
    };
    window.addEventListener('visibilitychange', handleVisibilityOrFocus);
    window.addEventListener('focus', handleVisibilityOrFocus);
    return () => {
      window.removeEventListener('visibilitychange', handleVisibilityOrFocus);
      window.removeEventListener('focus', handleVisibilityOrFocus);
    };
  }, [loadAccounts]);

  // Clean up OAuth on unmount
  useEffect(() => {
    return () => {
      if (activeOAuthState.current) {
        void handler.mailOAuthCancel(activeOAuthState.current);
      }
    };
  }, [handler]);

  const cancelOAuth = useCallback(async () => {
    if (activeOAuthState.current) {
      const state = activeOAuthState.current;
      activeOAuthState.current = null;
      await handler.mailOAuthCancel(state);
    }
    setView('list');
  }, [handler]);

  const removeAccount = async (account: MailAccount) => {
    if (busy) return;
    const remove = await confirm({
      title: t('mailSettings.accounts.removeConfirmTitle', {email: account.email}),
      message: t('mailSettings.accounts.removeConfirmMessage'),
      confirmLabel: t('mailSettings.accounts.removeAccount'),
      danger: true,
    });
    if (!remove) return;
    setBusy(true);
    try {
      const {ok, error} = await handler.mailDeleteAccount(account.id);
      if (!ok) {
        const text = t(mailSettingsFailureKey(error, 'mailSettings.accounts.removeFailed'));
        setFeedback({kind: 'error', error: error ? {text, detail: errorDetail(error)} : text});
        return;
      }
      setFeedback({kind: 'success', message: t('mailSettings.accounts.removed', {email: account.email})});
      await loadAccounts();
    } catch (err) {
      setFeedback({kind: 'error', error: mailPlainError(err, t('mailSettings.accounts.removeFailed'))});
    } finally {
      setBusy(false);
    }
  };

  const reconnectAccount = async (account: MailAccount) => {
    try {
      const {ok, error} = await handler.mailReconnectAccount(account.id);
      if (!ok) {
        const text = t(mailSettingsFailureKey(error, 'mailSettings.accounts.reconnectFailed'));
        setFeedback({kind: 'error', error: error ? {text, detail: errorDetail(error)} : text});
        return;
      }
      setFeedback({kind: 'success', message: t('mailSettings.accounts.reconnecting', {email: account.email})});
      await loadAccounts();
    } catch (err) {
      setFeedback({kind: 'error', error: mailPlainError(err, t('mailSettings.accounts.reconnectFailed'))});
    }
  };

  const startOAuth = async (provider: OAuthProvider) => {
    const attempt = ++oauthAttempt.current;
    setBusy(true);
    setFeedback(null);
    setOAuthProvider(provider);
    preOAuthIds.current = new Set(accounts.map(account => account.id));
    try {
      const {ok, resultJson, error} = await handler.mailBeginOAuth(provider);
      if (!ok) {
        const text = localizedOAuthError(error?.code) ?? t('mailSettings.accounts.oauthUnavailable');
        setFeedback({kind: 'error', error: error ? {text, detail: errorDetail(error)} : text});
        return;
      }
      const oauthStart = parseOAuthStartResponse(resultJson);
      if (oauthStart === null) {
        setFeedback({kind: 'error', error: t('mailSettings.accounts.invalidAuthLink')});
        return;
      }
      if (attempt !== oauthAttempt.current || !mountedRef.current) {
        if (oauthStart.state) await handler.mailOAuthCancel(oauthStart.state);
        return;
      }
      activeOAuthState.current = oauthStart.state;
      if (oauthStart.authUrl) window.open(oauthStart.authUrl, '_blank', 'noopener,noreferrer');
      setView('oauth');
    } catch (err) {
      setFeedback({kind: 'error', error: mailPlainError(err, t('mailSettings.accounts.oauthUnavailable'))});
    } finally {
      setBusy(false);
    }
  };

  // A closed or blocked sign-in tab must not strand the user: start a fresh sign-in, which opens it again.
  const reopenOAuth = async () => {
    const state = activeOAuthState.current;
    activeOAuthState.current = null;
    if (state) await handler.mailOAuthCancel(state);
    await startOAuth(oauthProvider);
  };

  const resetImapForm = () => {
    trust.reset();
    setPassword('');
    setSmtpHost('');
    setImapPort('993');
    setSmtpPort('587');
    setImapEncryption('Tls');
    setSmtpEncryption('StartTls');
    setShowAdvanced(false);
    setProtocol('imap');
    setDeleteAfterDownload(false);
  };

  // The server fields describe one protocol, so switching starts them over.
  const changeProtocol = (next: IncomingProtocol) => {
    trust.reset();
    setProtocol(next);
    setImapHost('');
    setImapPort(next === 'pop3' ? '995' : '993');
    setImapEncryption('Tls');
  };

  const connectImap = async () => {
    if (trust.blocked) return;
    const username = email.trim();
    const host = imapHost.trim();
    if (!username || !password || !host) {
      setFeedback({kind: 'error', error: t('mailSettings.accounts.imapRequired')});
      return;
    }
    const imapPortNumber = parsePort(imapPort);
    const smtpPortNumber = parsePort(smtpPort);
    if (imapPortNumber === null || smtpPortNumber === null) {
      setShowAdvanced(true);
      setFeedback({kind: 'error', error: t('account.portRange')});
      return;
    }
    setBusy(true);
    setFeedback(null);
    const outgoingHost = smtpHost.trim() || guessSmtpHost(host);
    const incoming = protocol === 'pop3' ? {protocol, pop3_delete_after_download: deleteAfterDownload} : {};
    const requestJson = JSON.stringify({...incoming, email: username, display_name: username, auth_type: 'password', imap_host: host, imap_port: imapPortNumber, imap_encryption: imapEncryption, smtp_host: outgoingHost, smtp_port: smtpPortNumber, smtp_encryption: smtpEncryption, username, password, tls_pin_sha256: trust.pin});
    try {
      const probe = await handler.mailTestConnection(JSON.stringify({
        ...incoming, imap_host: host, imap_port: imapPortNumber, imap_encryption: imapEncryption,
        username, auth_type: 'password', password, tls_pin_sha256: trust.pin,
      }));
      if (!probe.ok) {
        if (trust.noteFailure(`${probe.error?.code ?? ''} ${probe.resultJson}`)) return;
        const text = t(mailSettingsFailureKey(probe.error, 'mailSettings.accounts.imapConnectFailed'));
        setFeedback({kind: 'error', error: probe.error ? {text, detail: errorDetail(probe.error)} : text});
        return;
      }
      const {ok, error} = await handler.mailAddAccount(requestJson);
      if (!ok) {
        if (trust.noteFailure(error?.code ?? '')) return;
        const text = t(mailSettingsFailureKey(error, 'mailSettings.accounts.addFailed'));
        setFeedback({kind: 'error', error: error ? {text, detail: errorDetail(error)} : text});
        return;
      }
      setEmail('');
      resetImapForm();
      setImapHost('');
      setFeedback({kind: 'success', message: t('mailSettings.accounts.added')});
      setView('list');
      await loadAccounts();
    } catch (err) {
      setFeedback({kind: 'error', error: mailPlainError(err, t('mailSettings.accounts.connectOrAddFailed'))});
    } finally {
      setBusy(false);
    }
  };

  return (
    <PaneShell pane={pane}>
      <div data-mail-settings-state={modelState.status}>
      {feedback ? (
        feedback.kind === 'error' ? (
          <div className="mb-6 rounded-lg border border-destructive/30 bg-destructive/10 px-4 py-3 text-sm text-destructive">
            <ErrorNote error={feedback.error} className="text-sm text-destructive" />
          </div>
        ) : (
          <Alert className="mb-6" variant="success">
            <AlertDescription>{feedback.message}</AlertDescription>
          </Alert>
        )
      ) : null}

      <SectionCard
        title={t('mailSettings.accounts.connectedTitle')}
        description={t('mailSettings.accounts.connectedDescription')}
        action={view === 'list' ? (
          <Button type="button" size="sm" variant="outline" onClick={() => { setFeedback(null); setView('picker'); }}>
            <Plus aria-hidden="true" />
            {t('mailSettings.accounts.addAccount')}
          </Button>
        ) : null}>
        {modelState.status === 'loading' ? (
          <div className="flex items-center gap-3 border-b border-border px-6 py-6 text-sm text-muted-foreground">
            <Loader2 className="size-4 animate-spin" aria-hidden="true" />
            {t('mailSettings.accounts.loading')}
          </div>
        ) : null}

        {modelState.status === 'unavailable' || modelState.status === 'error' ? (
          <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border px-6 py-4 text-sm text-muted-foreground">
            <span>{modelState.message}</span>
            <Button type="button" size="sm" variant="outline" onClick={() => { void loadAccounts(); }}>{t('mailSettings.common.retry')}</Button>
          </div>
        ) : null}

        {modelState.status === 'empty' ? (
          <div className="border-b border-border px-6 py-4 text-sm leading-6 text-muted-foreground">
            {t('mailSettings.accounts.empty')}
          </div>
        ) : null}

        {orderedAccounts.map((account, index) => {
          const shown = displayFor(account.id, accountIds, accountDisplay);
          const needsAttention = account.status !== '' && account.status !== 'connected' && account.status !== 'ok';
          const colorName = (color: string) => {
            const name = ACCOUNT_COLOR_NAMES[color];
            return name ? t(`mailSettings.accounts.colors.${name.toLowerCase()}`, {defaultValue: name}) : color;
          };
          const secondary = [account.displayName, account.provider].filter(Boolean).join(' · ');
          return (
            <div key={account.id} className="flex items-center gap-3 border-b border-border px-6 py-4">
              <span className={cn(
                'flex size-8 shrink-0 items-center justify-center rounded-full',
                needsAttention ? 'bg-destructive/10 text-destructive' : 'bg-status-success/10 text-status-success-on')}>
                {needsAttention ? <RefreshCw className="size-4" aria-hidden="true" /> : <Check className="size-4" aria-hidden="true" />}
              </span>
              <div className="min-w-0 flex-1">
                <p className="truncate text-sm font-medium text-foreground">{account.email}</p>
                {secondary ? <p className="mt-0.5 truncate text-xs text-muted-foreground">{secondary}</p> : null}
                <div className="mt-2 flex flex-wrap items-center gap-2">
                  <div role="radiogroup" aria-label={t('mailSettings.accounts.colorFor', {email: account.email})} className="flex flex-wrap items-center">
                    {ACCOUNT_PALETTE.map(color => (
                      <button
                        key={color}
                        type="button"
                        role="radio"
                        aria-checked={shown.color === color}
                        aria-label={colorName(color)}
                        title={colorName(color)}
                        className="group/swatch flex size-6 items-center justify-center rounded-full pointer-coarse:size-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                        onClick={() => { runDisplayChange(setAccountColor(account.id, color)); }}
                      >
                        <span
                          className={cn('flex size-4 items-center justify-center rounded-full pointer-coarse:size-6', shown.color !== color && 'group-hover/swatch:scale-110')}
                          style={{backgroundColor: color, color: inkOn(color)}}
                        >
                          {shown.color === color ? <Check className="size-3" strokeWidth={3} aria-hidden="true" /> : null}
                        </span>
                      </button>
                    ))}
                  </div>
                  <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
                    {t('mailSettings.accounts.shortName')}
                  <Input
                    key={shown.alias ?? ''}
                    aria-label={t('mailSettings.accounts.shortNameFor', {email: account.email})}
                    placeholder={account.email.split('@')[0]}
                    defaultValue={shown.alias ?? ''}
                    maxLength={24}
                    className="h-7 w-32 text-xs pointer-coarse:h-11"
                    onBlur={event => {
                      if (event.currentTarget.value.trim() !== (shown.alias ?? '')) runDisplayChange(setAccountAlias(account.id, event.currentTarget.value));
                    }}
                    onKeyDown={event => { if (event.key === 'Enter') event.currentTarget.blur(); }}
                  />
                  </label>
                  <label className="flex min-h-6 cursor-pointer pointer-coarse:min-h-11 items-center gap-1.5 text-xs text-muted-foreground">
                    <input
                      type="checkbox"
                      className="size-4 accent-primary"
                      checked={!accountDisplay.aiExcluded.includes(account.id)}
                      onChange={event => { runDisplayChange(setAccountAiAccess(account.id, event.currentTarget.checked)); }}
                    />
                    {t('mailSettings.accounts.assistantCanRead')}
                  </label>
                </div>
              </div>
              <div className="flex shrink-0 flex-col">
                <Button type="button" size="icon" variant="ghost" className="size-6 pointer-coarse:size-11" disabled={index === 0} aria-label={t('mailSettings.accounts.moveUp', {email: account.email})} onClick={() => { moveAccount(index, -1); }}>
                  <ArrowUp aria-hidden="true" />
                </Button>
                <Button type="button" size="icon" variant="ghost" className="size-6 pointer-coarse:size-11" disabled={index === orderedAccounts.length - 1} aria-label={t('mailSettings.accounts.moveDown', {email: account.email})} onClick={() => { moveAccount(index, 1); }}>
                  <ArrowDown aria-hidden="true" />
                </Button>
              </div>
              <Button type="button" size="icon" variant="ghost" className="size-8 shrink-0 pointer-coarse:size-11 text-muted-foreground hover:text-foreground" aria-label={t('mailSettings.accounts.editFor', {email: account.email})} title={t('common.edit')} onClick={() => { setEditingAccountId(account.id); }}>
                <Pencil aria-hidden="true" />
              </Button>
              {needsAttention ? (
                <Button type="button" size="sm" variant="outline" aria-label={t('mailSettings.accounts.reconnectFor', {email: account.email})} onClick={() => { void reconnectAccount(account); }}>
                  <RefreshCw aria-hidden="true" />
                  {t('mailSettings.accounts.reconnect')}
                </Button>
              ) : null}
              <Button type="button" size="icon" variant="ghost" className="size-8 shrink-0 pointer-coarse:size-11 text-muted-foreground hover:text-destructive" disabled={busy} aria-label={t('mailSettings.accounts.removeFor', {email: account.email})} onClick={() => { void removeAccount(account); }}>
                <Trash2 aria-hidden="true" />
              </Button>
            </div>
          );
        })}

        {view === 'picker' ? (
          <div className="border-b border-border px-6 py-5">
            <div className="mb-4 grid gap-3 sm:grid-cols-3">
              {ADD_OPTIONS.map(option => {
                const Icon = option.icon;
                return (
                  <button
                    key={option.title}
                    type="button"
                    disabled={busy}
                    className="group flex min-h-28 flex-col items-start justify-between rounded-xl border border-border bg-background/60 p-4 text-left shadow-sm transition duration-150 hover:-translate-y-0.5 hover:bg-muted/50 hover:shadow-md focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
                    onClick={() => {
                      if (option.view === 'oauth') {
                        void startOAuth(option.provider);
                      } else {
                        setFeedback(null);
                        setView(option.view);
                      }
                    }}>
                    <span className="flex size-9 items-center justify-center rounded-lg border border-border bg-card shadow-sm">
                      <Icon className="size-4 text-muted-foreground transition-colors group-hover:text-foreground" aria-hidden="true" />
                    </span>
                    <span>
                      <span className="block text-sm font-semibold text-foreground">{'titleKey' in option ? t(option.titleKey) : option.title}</span>
                      <span className="mt-1 block text-xs text-muted-foreground">{t(option.bodyKey)}</span>
                    </span>
                  </button>
                );
              })}
            </div>
            <Button type="button" size="sm" variant="ghost" className="px-0 text-muted-foreground hover:bg-transparent hover:text-foreground" onClick={() => { ++oauthAttempt.current; setView('list'); }}>
              <ArrowLeft aria-hidden="true" />
              {t('common.cancel')}
            </Button>
          </div>
        ) : null}

        {view === 'oauth' ? (
          <div className="flex flex-col items-center gap-4 border-b border-border px-6 py-8 text-center">
            <Loader2 className="size-8 animate-spin text-muted-foreground" aria-hidden="true" />
            <div>
              <p className="text-sm font-semibold text-foreground">{t('mailSettings.accounts.waitingAuth')}</p>
              <p className="mt-1 text-xs text-muted-foreground">
                {t('mailSettings.accounts.finishSignIn', {provider: oauthProvider === 'gmail' ? 'Google' : 'Microsoft'})}
              </p>
            </div>
            <div className="flex flex-wrap items-center justify-center gap-2">
              <Button type="button" size="sm" variant="outline" disabled={busy} onClick={() => { void reopenOAuth(); }}>
                {busy ? <Loader2 className="animate-spin" aria-hidden="true" /> : <RefreshCw aria-hidden="true" />}
                {t('onboarding.oauthReopen')}
              </Button>
              <Button type="button" size="sm" variant="ghost" onClick={cancelOAuth}>{t('common.cancel')}</Button>
            </div>
          </div>
        ) : null}

        {view === 'exchange' ? (
          <div className="border-b border-border px-6 py-5">
            <ExchangeSetup
              onBack={() => setView('picker')}
              onSuccess={() => {
                setFeedback({kind: 'success', message: t('mailSettings.accounts.added')});
                setView('list');
                void loadAccounts();
              }}
            />
          </div>
        ) : null}

        {view === 'imap' ? (
          <div className="flex flex-col gap-4 border-b border-border px-6 py-5">
            <MailField id="mail-account-email" label={t('mailSettings.accounts.email')} type="email" value={email} placeholder="you@example.com" onChange={setEmail} />
            <MailField id="mail-account-app-password" label={t('mailSettings.accounts.appPassword')} type="password" value={password} placeholder={t('mailSettings.accounts.appPasswordPlaceholder')} onChange={setPassword} />
            <IncomingProtocolFields
              protocol={protocol}
              onProtocolChange={changeProtocol}
              deleteAfterDownload={deleteAfterDownload}
              onDeleteAfterDownloadChange={setDeleteAfterDownload}
            />
            <MailField id="mail-account-imap-host" label={t(protocol === 'pop3' ? 'mailSettings.accounts.pop3Host' : 'mailSettings.accounts.imapHost')} value={imapHost} placeholder={protocol === 'pop3' ? 'pop.example.com' : 'imap.example.com'} onChange={setImapHost} />
            <button
              type="button"
              aria-expanded={showAdvanced}
              className="flex w-fit items-center gap-1 text-sm text-muted-foreground hover:text-foreground pointer-coarse:min-h-11"
              onClick={() => setShowAdvanced(!showAdvanced)}>
              {showAdvanced ? <ChevronDown className="size-4" aria-hidden="true" /> : <ChevronRight className="size-4" aria-hidden="true" />}
              {t('onboarding.advancedSettings')}
            </button>
            {showAdvanced ? (
              <div className="grid gap-4 border-l border-border pl-3 sm:grid-cols-2">
                <ServerFields
                  idPrefix="mail-account-imap"
                  title={t(protocol === 'pop3' ? 'account.pop3Incoming' : 'account.imapIncoming')}
                  encryptions={protocol === 'pop3' ? ENCRYPTED : ENCRYPTIONS}
                  host={null}
                  port={imapPort}
                  encryption={imapEncryption}
                  onPortChange={setImapPort}
                  onEncryptionChange={setImapEncryption}
                />
                <ServerFields
                  idPrefix="mail-account-smtp"
                  title={t('account.smtpOutgoing')}
                  host={{value: smtpHost, placeholder: guessSmtpHost(imapHost.trim()) || 'smtp.example.com', onChange: setSmtpHost}}
                  port={smtpPort}
                  encryption={smtpEncryption}
                  onPortChange={setSmtpPort}
                  onEncryptionChange={setSmtpEncryption}
                />
              </div>
            ) : null}
            <MailServerTrustPanel
              trust={trust}
              copy={(key, fallback, values) => t(key, {...values, defaultValue: fallback})}
            />
            <div className="flex items-center gap-2">
              <Button type="button" disabled={busy || trust.blocked} onClick={() => { void connectImap(); }}>
                {busy ? t('mailSettings.accounts.testingConnection') : t('mailSettings.accounts.connectAccount')}
              </Button>
              <Button type="button" variant="ghost" disabled={busy} onClick={() => { resetImapForm(); setView('picker'); }}>
                <ArrowLeft aria-hidden="true" />
                {t('common.back')}
              </Button>
            </div>
          </div>
        ) : null}
      </SectionCard>
      </div>
      {editingAccountId ? (
        <EditAccountModal
          accountId={editingAccountId}
          isOpen
          onClose={() => setEditingAccountId(null)}
          onAccountUpdated={() => { void loadAccounts(); }}
        />
      ) : null}
      {desktopApp ? <DefaultMailApp /> : null}
    </PaneShell>
  );
}

/** Port and encryption (and, for outgoing mail, the host) of one mail server. */
function ServerFields(
    {idPrefix, title, host, port, encryption, encryptions = ENCRYPTIONS, onPortChange, onEncryptionChange}: {
      readonly idPrefix: string;
      readonly title: string;
      readonly host: {readonly value: string; readonly placeholder: string; readonly onChange: (value: string) => void} | null;
      readonly port: string;
      readonly encryption: Encryption;
      readonly encryptions?: readonly Encryption[];
      readonly onPortChange: (value: string) => void;
      readonly onEncryptionChange: (value: Encryption) => void;
    }) {
  const {t} = useTranslation();
  const encryptionLabel = (value: Encryption) =>
    value === 'Tls' ? 'TLS' : value === 'StartTls' ? 'STARTTLS' : t('account.encryptionNone');
  return (
    <fieldset className="min-w-0 space-y-3">
      <legend className="mb-2 text-xs font-semibold text-muted-foreground">{title}</legend>
      {host ? (
        <MailField id={`${idPrefix}-host`} label={t('account.host')} value={host.value} placeholder={host.placeholder} onChange={host.onChange} />
      ) : null}
      <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-2">
        <MailField id={`${idPrefix}-port`} label={t('account.port')} type="number" value={port} placeholder="" onChange={onPortChange} />
        <div className="space-y-1.5">
          <label htmlFor={`${idPrefix}-encryption`} className="text-sm font-medium text-foreground">{t('account.encryption')}</label>
          <Select value={encryption} onValueChange={value => { if ((ENCRYPTIONS as readonly string[]).includes(value)) onEncryptionChange(value as Encryption); }}>
            <SelectTrigger id={`${idPrefix}-encryption`} className="h-10 bg-background/70">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {encryptions.map(value => <SelectItem key={value} value={value}>{encryptionLabel(value)}</SelectItem>)}
            </SelectContent>
          </Select>
        </div>
      </div>
    </fieldset>
  );
}

function MailField(
    {id, label, type = 'text', value, placeholder, onChange}: {
      readonly id: string;
      readonly label: string;
      readonly type?: string;
      readonly value: string;
      readonly placeholder: string;
      readonly onChange: (value: string) => void;
    }) {
  return (
    <div className="space-y-1.5">
      <label htmlFor={id} className="text-sm font-medium text-foreground">{label}</label>
      <Input
        id={id}
        type={type}
        value={value}
        placeholder={placeholder}
        className={cn('h-10 bg-background/70', type === 'password' && 'tracking-wide')}
        onChange={event => onChange(event.target.value)}
      />
    </div>
  );
}
