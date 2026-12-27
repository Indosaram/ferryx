// Copyright 2026 Maho Browser. All rights reserved.

import {useState} from 'react';

import type {
  MailAccount,
  MailOnboardingAction,
  MailOnboardingProps,
} from './mail_onboarding_api';
import {
  defaultMailOnboardingStringLookup,
  deleteMailAccountWithConfirmation,
  getMailOnboardingActionFlags,
  isMailHelperUnavailableError,
  parseMailAccounts,
  toSafeMailErrorMessage,
} from './mail_onboarding_api';
import type {MailServerEncryption, ProviderId, SetupStep} from './mail_onboarding_config';
import {isOAuthProvider, isPrimaryProviderId, PROVIDERS} from './mail_onboarding_config';
import type {MailOnboardingViewModel, TranslationProviderChoice} from './mail_onboarding_controller_types';
import {
  buildMailCredentialsRequestJson,
  deriveDisplayNameFromEmail,
  parseMailCredentialPorts,
} from './mail_onboarding_helpers';
import {useMailOnboardingAiConfig, useMailOnboardingLifecycle} from './mail_onboarding_lifecycle_hooks';
import {createMailOnboardingCopy, defaultConfirmDeleteAccount} from './mail_onboarding_strings';
import {useMailServerTrust} from './use_mail_server_trust';

export function useMailOnboardingController({
  api,
  accounts,
  onAccountsChange,
  config,
  t = defaultMailOnboardingStringLookup,
  confirmDeleteAccount,
}: MailOnboardingProps): MailOnboardingViewModel {
  const copy = createMailOnboardingCopy(t);
  const hasTranslationStep = config.steps.includes('translation');
  const [step, setStep] = useState<SetupStep>('provider');
  const [selectedProvider, setSelectedProvider] = useState<ProviderId | null>(null);
  const [email, setEmail] = useState('');
  const [username, setUsername] = useState('');
  const [usernameTouched, setUsernameTouched] = useState(false);
  const [displayName, setDisplayName] = useState('');
  const [password, setPassword] = useState('');
  const [imapHost, setImapHost] = useState('');
  const [smtpHost, setSmtpHost] = useState('');
  const [imapPortText, setImapPortText] = useState('993');
  const [smtpPortText, setSmtpPortText] = useState('587');
  const [imapEncryption, setImapEncryption] = useState<MailServerEncryption>('Tls');
  const [smtpEncryption, setSmtpEncryption] = useState<MailServerEncryption>('StartTls');
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [serverTouched, setServerTouched] = useState(false);
  const [action, setAction] = useState<MailOnboardingAction | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [testSuccess, setTestSuccess] = useState(false);
  const [showAllProviders, setShowAllProviders] = useState(false);
  const {lifecycleRef, oauthAccountIds, mailServiceStatus, setMailServiceStatus} = useMailOnboardingLifecycle({
    api,
    accounts,
    onAccountsChange,
    config,
    hasTranslationStep,
    setAction,
    setStep,
    setError,
  });
  const {checkingAiConfig, isAiConfigured} = useMailOnboardingAiConfig(step, api);

  const busy = action !== null;
  const actionFlags = getMailOnboardingActionFlags(action);
  const visibleProviders = showAllProviders ? PROVIDERS : PROVIDERS.filter(provider => isPrimaryProviderId(provider.id));

  const trust = useMailServerTrust({
    email,
    provider: selectedProvider,
    servers: {imapHost, imapPortText, imapEncryption, smtpHost, smtpPortText, smtpEncryption},
    serverTouched,
    probe: async (request) => {
      const result = await api.probeServerCertificate(JSON.stringify(request));
      if (!result.ok) throw new Error(result.resultJson);
      return JSON.parse(result.resultJson);
    },
    discover: async (address) => {
      const result = await api.discoverMailSettings(address);
      if (!result.ok) throw new Error(result.resultJson);
      return JSON.parse(result.resultJson);
    },
    apply: (servers, login) => {
      setImapHost(servers?.imapHost ?? '');
      setImapPortText(String(servers?.imapPort ?? 993));
      setImapEncryption(servers?.imapEncryption ?? 'Tls');
      setSmtpHost(servers?.smtpHost ?? '');
      setSmtpPortText(String(servers?.smtpPort ?? 587));
      setSmtpEncryption(servers?.smtpEncryption ?? 'StartTls');
      if (login && !usernameTouched) setUsername(login);
    },
  });

  const resetCredentials = () => {
    trust.reset();
    setPassword('');
    setTestSuccess(false);
  };

  const selectProvider = async (provider: ProviderId) => {
    resetCredentials();
    // A login name belongs to one provider; start again from the address.
    setUsername(email);
    setUsernameTouched(false);
    setSelectedProvider(provider);
    setError(null);
    setTestSuccess(false);
    if (!isOAuthProvider(provider)) {
      setShowAdvanced(provider === 'other');
      setStep('credentials');
      return;
    }
    setAction('oauth');
    oauthAccountIds.current = new Set(accounts.map(account => account.id));
    const lifecycle = lifecycleRef.current;
    if (!lifecycle) {
      setAction(null);
      setError(copy('onboarding.oauthUnavailable', 'OAuth is unavailable. Try IMAP instead.'));
      return;
    }
    lifecycle.setOauthAccountIds(oauthAccountIds.current);
    try {
      const beginResult = await lifecycle.beginOAuth(provider);
      if (beginResult.ok === false && beginResult.cancelled) return;
      if (beginResult.ok === false) {
        setAction(null);
        setError(beginResult.errorMessage);
        return;
      }
      setStep('oauth');
    } catch {
      setAction(null);
      setError(copy('onboarding.oauthUnavailable', 'OAuth is unavailable. Try IMAP instead.'));
    }
  };

  const markServersTouched = () => {
    trust.onServersTouched();
    setServerTouched(true);
  };

  const applyServerTouched = (setter: (value: string) => void, value: string) => {
    setter(value);
    markServersTouched();
  };

  const handleEmailBlur = () => {
    if (!email.includes('@') || serverTouched) return;
    trust.onEmailBlur();
    if (!displayName) setDisplayName(deriveDisplayNameFromEmail(email));
  };

  const parsePortsForSubmit = (includeSmtp: boolean) => {
    const result = parseMailCredentialPorts(imapPortText, smtpPortText, includeSmtp);
    if (!result.ok) setError(copy('account.portRange', 'Port numbers must be between 1 and 65535.'));
    return result.ok ? result.ports : null;
  };

  const buildRequestJson = (mode: 'test' | 'add', ports: {readonly imap: number; readonly smtp: number}) => buildMailCredentialsRequestJson({
    mode,
    email,
    username,
    displayName,
    password,
    imapHost,
    imapPort: ports.imap,
    imapEncryption,
    smtpHost,
    smtpPort: ports.smtp,
    smtpEncryption,
    tlsPinSha256: trust.pin,
  });

  const handleTestConnection = async () => {
    if (trust.blocked) return;
    if (!email.trim() || !password || !imapHost.trim()) {
      setError(copy('onboarding.testRequiredFields', 'Email, password, and IMAP host are required.'));
      return;
    }
    const ports = parsePortsForSubmit(false);
    if (!ports) return;
    setAction('testing');
    setError(null);
    setTestSuccess(false);
    try {
      const result = await api.testConnection(buildRequestJson('test', ports));
      if (!result.ok) {
        if (trust.noteFailure(result.resultJson)) return;
        const isHelperUnavailable = isMailHelperUnavailableError(result.resultJson);
        if (isHelperUnavailable) setMailServiceStatus('preparing');
        const fallback = isHelperUnavailable
          ? copy('onboarding.mailPreparing', 'Mail is still getting ready. We will retry automatically.')
          : copy('onboarding.testFailed', 'Could not connect to the IMAP server.');
        setError(toSafeMailErrorMessage(result.resultJson, fallback));
        return;
      }
      setTestSuccess(true);
    } catch {
      setError(copy('onboarding.testFailed', 'Could not connect to the IMAP server.'));
    } finally {
      setAction(null);
    }
  };

  const handleAddAccount = async () => {
    if (trust.blocked) return;
    const emailRegex = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;
    if (!emailRegex.test(email.trim())) {
      setError(copy('onboarding.invalidEmail', 'Please enter a valid email address.'));
      return;
    }
    if (!password || !imapHost.trim() || !smtpHost.trim()) {
      setError(copy('account.requiredFields', 'Please fill in all required fields.'));
      return;
    }
    const ports = parsePortsForSubmit(true);
    if (!ports) return;
    setAction('adding');
    setError(null);
    try {
      const result = await api.addAccount(buildRequestJson('add', ports));
      if (!result.ok) {
        if (trust.noteFailure(result.resultJson)) return;
        const isHelperUnavailable = isMailHelperUnavailableError(result.resultJson);
        if (isHelperUnavailable) setMailServiceStatus('preparing');
        const fallback = isHelperUnavailable
          ? copy('onboarding.mailPreparing', 'Mail is still getting ready. We will retry automatically.')
          : copy('onboarding.addFailed', 'Could not add this mail account.');
        setError(toSafeMailErrorMessage(result.resultJson, fallback));
        return;
      }
      resetCredentials();
      setStep(hasTranslationStep ? 'translation' : 'success');
      try {
        const accountsResult = await api.listAccounts();
        if (accountsResult.ok) {
          const parsed = parseMailAccounts(accountsResult.resultJson);
          if (parsed) onAccountsChange(parsed);
        }
      } catch (error) {
        // Creation succeeded. Account events or window focus will reconcile the list.
        console.error('Mail account added, but account list refresh failed', error);
      }
    } catch {
      setError(copy('onboarding.addFailed', 'Could not add this mail account.'));
    } finally {
      setAction(null);
    }
  };

  const handleDeleteAccount = async (account: MailAccount) => {
    setAction('deleting');
    setError(null);
    try {
      const outcome = await deleteMailAccountWithConfirmation({
        account,
        accounts,
        confirmDelete: confirmDeleteAccount ?? defaultConfirmDeleteAccount(copy),
        deleteAccount: api.deleteAccount,
        failureMessage: copy(
          'onboarding.deleteFailed',
          'Could not delete this mail account.',
        ),
      });
      switch (outcome.kind) {
        case 'cancelled':
          return;
        case 'deleted':
          onAccountsChange(outcome.accounts);
          return;
        case 'failed':
          setError(outcome.errorMessage);
          return;
      }
    } catch {
      setError(copy('onboarding.deleteFailed', 'Could not delete this mail account.'));
    } finally {
      setAction(null);
    }
  };

  const selectTranslationProvider = async (provider: TranslationProviderChoice) => {
    if (!api.setTranslationProvider) {
      setError(copy('onboarding.translationUnavailable', 'Translation setup is unavailable right now.'));
      return;
    }
    setAction('translation');
    setError(null);
    try {
      const ok = await api.setTranslationProvider(provider);
      if (ok) {
        setStep('success');
      } else {
        setError(copy('onboarding.translationConfigFailed', 'Failed to configure translation setting.'));
      }
    } catch {
      setError(copy('onboarding.translationConfigFailed', 'Failed to configure translation setting.'));
    } finally {
      setAction(null);
    }
  };

  return {
    copy,
    step,
    stepperSteps: config.steps,
    accounts,
    busy,
    selectedProvider,
    providerState: {visibleProviders, hasHiddenProviders: visibleProviders.length < PROVIDERS.length, showAllProviders, mailServiceStatus, error, busy},
    providerActions: {onSelectProvider: selectProvider, onShowAllProvidersChange: setShowAllProviders},
    credentialsState: {selectedProvider, email, username, displayName, password, imapHost, smtpHost, imapPortText, smtpPortText, imapEncryption, smtpEncryption, showAdvanced, error, testSuccess, busy, actionFlags, trust},
    credentialsActions: {
      onBack: () => { resetCredentials(); setStep('provider'); setSelectedProvider(null); setError(null); },
      onEmailChange: (value) => {
        setEmail(value);
        if (!usernameTouched) setUsername(value);
      },
      onUsernameChange: (value) => {
        setUsername(value);
        setUsernameTouched(true);
      },
      onDisplayNameChange: setDisplayName,
      onPasswordChange: setPassword,
      onEmailBlur: handleEmailBlur,
      onToggleAdvanced: () => setShowAdvanced(!showAdvanced),
      onImapHostChange: value => applyServerTouched(setImapHost, value),
      onSmtpHostChange: value => applyServerTouched(setSmtpHost, value),
      onImapPortTextChange: value => applyServerTouched(setImapPortText, value),
      onSmtpPortTextChange: value => applyServerTouched(setSmtpPortText, value),
      onImapEncryptionChange: value => { setImapEncryption(value); markServersTouched(); },
      onSmtpEncryptionChange: value => { setSmtpEncryption(value); markServersTouched(); },
      onTestConnection: handleTestConnection,
      onAddAccount: handleAddAccount,
    },
    translationState: {busy, checkingAiConfig, isAiConfigured, error},
    onCancelOAuth: () => {
      lifecycleRef.current?.cancelActiveOAuth();
      setStep('provider');
      setSelectedProvider(null);
      setAction(null);
    },
    onRetryOAuth: () => {
      if (!selectedProvider || !isOAuthProvider(selectedProvider)) return;
      lifecycleRef.current?.cancelActiveOAuth();
      void selectProvider(selectedProvider);
    },
    onDeleteAccount: handleDeleteAccount,
    onSelectTranslationProvider: selectTranslationProvider,
    onComplete: () => api.onComplete(),
  };
}
