// Copyright 2026 Maho Browser. All rights reserved.

import {useCallback, useEffect, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';
import { useConfirm } from '../app/components/ui/ConfirmDialog';
import {Loader2, Key, Shield, Trash2, Check} from 'lucide-react';
import {Button} from '../common/ui/button';
import {Input} from '../common/ui/input';
import {Select, SelectContent, SelectItem, SelectTrigger, SelectValue} from '../common/ui/select';
import {PaneShell, SectionCard} from './shell';
import {classifyMailSettingsFailure, createMailSettingsContentState, type MailSettingsState} from './mail_settings_state';
import type {PaneDefinition} from './models';
import type {MahoSettingsStore} from './store';

interface PgpKeyInfo {
  key_id: string;
  email: string;
  fingerprint: string;
  is_default: boolean;
  has_private_key: boolean;
  expires_at: number;
}

interface SmimeIdentityInfo {
  id: string;
  email: string;
  display_name: string;
  is_default: boolean;
  has_private_key: boolean;
  expires_at: number;
}

interface MailAccountOption {
  id: string;
  email: string;
}

function parseAccountOptions(resultJson: string): MailAccountOption[] | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(resultJson);
  } catch {
    return null;
  }
  if (!Array.isArray(parsed)) {
    return null;
  }
  const options: MailAccountOption[] = [];
  for (const value of parsed) {
    if (typeof value === 'object' && value !== null &&
        'id' in value && typeof value.id === 'string' &&
        'email' in value && typeof value.email === 'string') {
      options.push({id: value.id, email: value.email});
    }
  }
  return options;
}

export function MailSecurityPane({pane, store}: {pane: PaneDefinition; store: MahoSettingsStore}) {
  const {t} = useTranslation();
  const confirm = useConfirm();
  const handler = store.getHandler();
  const router = store.getCallbackRouter();
  const mountedRef = useRef(true);
  const securityRequest = useRef(0);

  const [accounts, setAccounts] = useState<MailAccountOption[]>([]);
  const [selectedAccountId, setSelectedAccountId] = useState('');
  const [pgpKeys, setPgpKeys] = useState<PgpKeyInfo[]>([]);
  const [smimeIdentities, setSmimeIdentities] = useState<SmimeIdentityInfo[]>([]);
  const [modelState, setModelState] = useState<MailSettingsState<MailAccountOption[]>>({status: 'loading'});
  const [error, setError] = useState('');

  const [success, setSuccess] = useState('');

  const [generatingPgp, setGeneratingPgp] = useState(false);
  const [showGenerateForm, setShowGenerateForm] = useState(false);
  const [genEmail, setGenEmail] = useState('');
  const [genPassphrase, setGenPassphrase] = useState('');

  const [importingPgp, setImportingPgp] = useState(false);
  const [importKeyBlock, setImportKeyBlock] = useState('');
  const [importPassphrase, setImportPassphrase] = useState('');

  const [importingSmime, setImportingSmime] = useState(false);
  const [importP12Data, setImportP12Data] = useState('');
  const [importSmimePassphrase, setImportSmimePassphrase] = useState('');

  useEffect(() => {
    // StrictMode mounts, unmounts and mounts again; a ref set false by the first cleanup must come back.
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadAccounts = useCallback(async () => {
    setModelState({status: 'loading'});
    try {
      const {ok, resultJson, error} = await handler.mailListAccounts();
      if (!mountedRef.current) return;
      if (!ok) {
        setModelState(classifyMailSettingsFailure(error ?? {message: resultJson}, t('mailSettings.security.accountsLoadFailed')));
        return;
      }
      const options = parseAccountOptions(resultJson);
      if (options === null) {
        setModelState({status: 'error', message: t('mailSettings.accounts.invalidData')});
        return;
      }
      setAccounts(options);
      setModelState(createMailSettingsContentState(options));
      setSelectedAccountId((prev) =>
        prev && options.some((a) => a.id === prev)
          ? prev
          : (options.length > 0 ? options[0].id : ''));
    } catch {
      if (!mountedRef.current) return;
      setModelState({status: 'error', message: t('mailSettings.security.accountsLoadFailed')});
    }
  }, [handler, t]);

  useEffect(() => {
    void loadAccounts();
  }, [loadAccounts]);

  const loadSecurityData = useCallback(async () => {
    const request = ++securityRequest.current;
    setPgpKeys([]);
    setSmimeIdentities([]);
    setError('');
    if (!selectedAccountId) return;
    try {
      const {ok: okPgp, resultJson: pgpJson} = await handler.mailListPgpKeys(selectedAccountId);
      if (!mountedRef.current || request !== securityRequest.current) return;
      const keys = okPgp && pgpJson ? JSON.parse(pgpJson) as PgpKeyInfo[] : [];
      if (!okPgp) fail(t('mailSettings.security.pgpLoadFailed'));

      const {ok: okSmime, resultJson: smimeJson} = await handler.mailListSmimeIdentities(selectedAccountId);
      if (!mountedRef.current || request !== securityRequest.current) return;
      setPgpKeys(keys);
      if (okSmime && smimeJson) {
        setSmimeIdentities(JSON.parse(smimeJson) as SmimeIdentityInfo[]);
      } else {
        fail(t('mailSettings.security.smimeLoadFailed'));
      }
    } catch {
      if (mountedRef.current && request === securityRequest.current) fail(t('mailSettings.security.keysLoadFailed'));
    }
  }, [handler, selectedAccountId, t]);

  useEffect(() => {
    void loadSecurityData();
    return () => { securityRequest.current += 1; };
  }, [loadSecurityData]);

  useEffect(() => {
    const securityListenerId = router.onMailSecurityChanged.addListener(() => {
      void loadSecurityData();
    });
    const accountsListenerId = router.onMailAccountsChanged.addListener(() => {
      void loadAccounts();
    });
    return () => {
      router.removeListener(securityListenerId);
      router.removeListener(accountsListenerId);
    };
  }, [router, loadAccounts, loadSecurityData]);

  // Key forms and in-flight results are per account. Reset on EVERY account
  // change (dropdown or a reload falling back to another account), and let an
  // operation started for one account never report into another's view.
  const accountRef = useRef(selectedAccountId);
  useEffect(() => {
    accountRef.current = selectedAccountId;
    setSuccess('');
    setShowGenerateForm(false);
    setGenEmail('');
    setGenPassphrase('');
    setGeneratingPgp(false);
    setImportingPgp(false);
    setImportKeyBlock('');
    setImportPassphrase('');
    setImportingSmime(false);
    setImportP12Data('');
    setImportSmimePassphrase('');
  }, [selectedAccountId]);
  const isCurrentAccount = (accountId: string) =>
    mountedRef.current && accountRef.current === accountId;

  // A success banner never outlives the next operation, error, or account switch.
  const fail = (message: string) => {
    setSuccess('');
    setError(message);
  };

  const generatePgp = async () => {
    if (!genEmail || !selectedAccountId) return;
    const accountId = selectedAccountId;
    setSuccess('');
    setGeneratingPgp(true);
    const {ok, error: err} = await handler.mailGeneratePgpKey(accountId, genEmail, genPassphrase);
    if (!isCurrentAccount(accountId)) return;
    setGeneratingPgp(false);
    if (ok) {
      setGenEmail('');
      setGenPassphrase('');
      setShowGenerateForm(false);
      setSuccess(t('mailSettings.security.pgpGenerated'));
      void loadSecurityData();
    } else {
      fail(err || t('mailSettings.security.pgpGenerateFailed'));
    }
  };

  const importPgp = async () => {
    if (!importKeyBlock || !selectedAccountId) return;
    const accountId = selectedAccountId;
    setSuccess('');
    const {ok, error: err} = await handler.mailImportPgpKey(accountId, importKeyBlock, importPassphrase || null);
    if (!isCurrentAccount(accountId)) return;
    if (ok) {
      setImportKeyBlock('');
      setImportPassphrase('');
      setImportingPgp(false);
      setSuccess(t('mailSettings.security.pgpImported'));
      void loadSecurityData();
    } else {
      fail(err || t('mailSettings.security.pgpImportFailed'));
    }
  };

  const importSmime = async () => {
    if (!importP12Data || !selectedAccountId) return;
    const accountId = selectedAccountId;
    setSuccess('');
    const {ok, error: err} = await handler.mailImportSmimeIdentity(accountId, importP12Data, importSmimePassphrase);
    if (!isCurrentAccount(accountId)) return;
    if (ok) {
      setImportP12Data('');
      setImportSmimePassphrase('');
      setImportingSmime(false);
      setSuccess(t('mailSettings.security.smimeImported'));
      void loadSecurityData();
    } else {
      fail(err || t('mailSettings.security.smimeImportFailed'));
    }
  };

  const deletePgp = async (key: PgpKeyInfo) => {
    const remove = await confirm({
      title: key.has_private_key ? t('mailSettings.security.deletePairTitle', {email: key.email}) : t('mailSettings.security.deletePublicTitle', {email: key.email}),
      message: key.has_private_key
        ? t('mailSettings.security.deletePairMessage')
        : t('mailSettings.rules.cannotUndo'),
      confirmLabel: t('mailSettings.security.deleteKey'),
      danger: true,
    });
    if (!remove) return;
    setSuccess('');
    const {ok} = await handler.mailDeletePgpKey(key.key_id);
    if (ok) {
      void loadSecurityData();
    } else {
      fail(t('mailSettings.security.pgpDeleteFailed'));
    }
  };

  const deleteSmime = async (identity: SmimeIdentityInfo) => {
    if (!(await confirm({title: t('mailSettings.security.deleteSmimeTitle', {email: identity.email}), message: t('mailSettings.security.deleteSmimeMessage'), confirmLabel: t('mailSettings.security.deleteCertificate'), danger: true}))) return;
    setSuccess('');
    const {ok} = await handler.mailDeleteSmimeIdentity(identity.id);
    if (ok) {
      void loadSecurityData();
    } else {
      fail(t('mailSettings.security.smimeDeleteFailed'));
    }
  };

  return (
    <PaneShell pane={pane}>
      <div data-mail-settings-state={modelState.status}>
      {modelState.status === 'loading' ? (
        <p className="py-4 text-center text-sm text-muted-foreground"><Loader2 className="mr-2 inline size-4 animate-spin" />{t('mailSettings.security.loading')}</p>
      ) : modelState.status === 'unavailable' || modelState.status === 'error' ? (
        <div className="flex flex-wrap items-center justify-between gap-3 p-4 text-sm text-muted-foreground"><span>{modelState.message}</span><Button type="button" size="sm" variant="outline" onClick={() => { void loadAccounts(); }}>{t('mailSettings.common.retry')}</Button></div>
      ) : (
        <div className="space-y-6">
          {error && <p className="p-4 text-sm text-destructive">{error}</p>}
          {success && <p className="p-4 text-sm text-status-success-on flex items-center gap-1"><Check className="size-4" />{success}</p>}
          {accounts.length === 0 ? (
            <p className="p-4 text-center text-sm text-muted-foreground">{t('mailSettings.security.noAccounts')}</p>
          ) : accounts.length > 0 ? (
            <SectionCard title={t('mailSettings.security.account')} description={t('mailSettings.security.accountDescription')}>
              <div className="flex items-center justify-between p-4">
                <h4 className="font-semibold text-sm">{t('mailSettings.security.mailAccount')}</h4>
                <Select value={selectedAccountId} onValueChange={setSelectedAccountId}>
                  <SelectTrigger className="w-[240px]" aria-label={t('mailSettings.security.mailAccount')}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {accounts.map((account) => (
                      <SelectItem key={account.id} value={account.id}>{account.email}</SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
            </SectionCard>
          ) : null}

          {accounts.length > 0 && (
          <>
          <SectionCard
            title={t('mailSettings.security.pgpTitle')}
            description={t('mailSettings.security.pgpDescription')}
            action={
              <div className="flex gap-2">
                <Button variant="outline" size="sm" onClick={() => setImportingPgp(true)}>{t('mailSettings.security.importKey')}</Button>
                <Button size="sm" onClick={() => {
                  setGenEmail(accounts.find(a => a.id === selectedAccountId)?.email || '');
                  setShowGenerateForm(true);
                }}>{t('mailSettings.security.generateKey')}</Button>
              </div>
            }
          >
            <div className="divide-y divide-border">
              {pgpKeys.map((key) => (
                <div key={key.key_id} className="flex items-center justify-between p-4">
                  <div className="flex items-start gap-3">
                    <Key className="size-4 mt-1 text-muted-foreground" />
                    <div>
                      <h4 className="font-semibold text-sm">{key.email} {key.is_default && <span className="text-xs text-primary font-normal">{t('mailSettings.signatures.defaultSuffix')}</span>}</h4>
                      <p className="text-xs text-muted-foreground font-mono">{t('mailSettings.security.fingerprint', {fingerprint: key.fingerprint})}</p>
                      <p className="text-xs text-muted-foreground">{t('mailSettings.security.type', {type: key.has_private_key ? t('mailSettings.security.keypair') : t('mailSettings.security.publicKey')})}</p>
                    </div>
                  </div>
                  <Button variant="outline" size="sm" aria-label={t('mailSettings.security.deletePgpFor', {email: key.email})} className="text-destructive hover:bg-destructive/10" onClick={() => deletePgp(key)}>
                    <Trash2 className="size-3.5" aria-hidden="true" />
                  </Button>
                </div>
              ))}
              {pgpKeys.length === 0 && (
                <p className="p-4 text-center text-sm text-muted-foreground">{t('mailSettings.security.noPgpKeys')}</p>
              )}
            </div>
          </SectionCard>

          {showGenerateForm && (
            <SectionCard title={t('mailSettings.security.generateTitle')}>
              <div className="space-y-4 p-4">
                <div className="grid gap-2">
                  <label htmlFor="pgp-gen-email" className="text-xs font-medium">{t('mailSettings.security.emailAddress')}</label>
                  <Input id="pgp-gen-email" value={genEmail} onChange={(e) => setGenEmail(e.target.value)} />
                </div>
                <div className="grid gap-2">
                  <label htmlFor="pgp-gen-passphrase" className="text-xs font-medium">{t('mailSettings.security.passphraseOptional')}</label>
                  <Input id="pgp-gen-passphrase" type="password" value={genPassphrase} onChange={(e) => setGenPassphrase(e.target.value)} />
                </div>
                <div className="flex gap-2 justify-end">
                  <Button variant="outline" onClick={() => { setShowGenerateForm(false); setGenEmail(''); setGenPassphrase(''); }}>{t('common.cancel')}</Button>
                  <Button onClick={generatePgp} disabled={generatingPgp || !genEmail.trim()}>{generatingPgp ? t('mailSettings.security.generating') : t('mailSettings.security.generate')}</Button>
                </div>
              </div>
            </SectionCard>
          )}

          {importingPgp && (
            <SectionCard title={t('mailSettings.security.importPgpTitle')}>
              <div className="space-y-4 p-4">
                <div className="grid gap-2">
                  <label htmlFor="pgp-import-keyblock" className="text-xs font-medium">{t('mailSettings.security.keyBlock')}</label>
                  <Input id="pgp-import-keyblock" value={importKeyBlock} onChange={(e) => setImportKeyBlock(e.target.value)} placeholder="-----BEGIN PGP PUBLIC KEY BLOCK-----" />
                </div>
                <div className="grid gap-2">
                  <label htmlFor="pgp-import-passphrase" className="text-xs font-medium">{t('mailSettings.security.keyPassphrase')}</label>
                  <Input id="pgp-import-passphrase" type="password" value={importPassphrase} onChange={(e) => setImportPassphrase(e.target.value)} />
                </div>
                <div className="flex gap-2 justify-end">
                  <Button variant="outline" onClick={() => { setImportingPgp(false); setImportKeyBlock(''); setImportPassphrase(''); }}>{t('common.cancel')}</Button>
                  <Button onClick={importPgp}>{t('mailSettings.security.import')}</Button>
                </div>
              </div>
            </SectionCard>
          )}

          <SectionCard
            title={t('mailSettings.security.smimeTitle')}
            description={t('mailSettings.security.smimeDescription')}
            action={
              <Button size="sm" onClick={() => setImportingSmime(true)}>{t('mailSettings.security.importCertificate')}</Button>
            }
          >
            <div className="divide-y divide-border">
              {smimeIdentities.map((id) => (
                <div key={id.id} className="flex items-center justify-between p-4">
                  <div className="flex items-start gap-3">
                    <Shield className="size-4 mt-1 text-muted-foreground" />
                    <div>
                      <h4 className="font-semibold text-sm">{id.email} {id.is_default && <span className="text-xs text-primary font-normal">{t('mailSettings.signatures.defaultSuffix')}</span>}</h4>
                      <p className="text-xs text-muted-foreground">{t('mailSettings.security.user', {name: id.display_name})}</p>
                    </div>
                  </div>
                  <Button variant="outline" size="sm" aria-label={t('mailSettings.security.deleteSmimeFor', {email: id.email})} className="text-destructive hover:bg-destructive/10" onClick={() => deleteSmime(id)}>
                    <Trash2 className="size-3.5" aria-hidden="true" />
                  </Button>
                </div>
              ))}
              {smimeIdentities.length === 0 && (
                <p className="p-4 text-center text-sm text-muted-foreground">{t('mailSettings.security.noSmime')}</p>
              )}
            </div>
          </SectionCard>

          {importingSmime && (
            <SectionCard title={t('mailSettings.security.importSmimeTitle')}>
              <div className="space-y-4 p-4">
                <div className="grid gap-2">
                  <label htmlFor="smime-import-p12" className="text-xs font-medium">{t('mailSettings.security.p12Data')}</label>
                  <Input id="smime-import-p12" value={importP12Data} onChange={(e) => setImportP12Data(e.target.value)} />
                </div>
                <div className="grid gap-2">
                  <label htmlFor="smime-import-passphrase" className="text-xs font-medium">{t('mailSettings.security.certificatePassphrase')}</label>
                  <Input id="smime-import-passphrase" type="password" value={importSmimePassphrase} onChange={(e) => setImportSmimePassphrase(e.target.value)} />
                </div>
                <div className="flex gap-2 justify-end">
                  <Button variant="outline" onClick={() => { setImportingSmime(false); setImportP12Data(''); setImportSmimePassphrase(''); }}>{t('common.cancel')}</Button>
                  <Button onClick={importSmime}>{t('mailSettings.security.import')}</Button>
                </div>
              </div>
            </SectionCard>
          )}
          </>
          )}
        </div>
      )}
      </div>
    </PaneShell>
  );
}
