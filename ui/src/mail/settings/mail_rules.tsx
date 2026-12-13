// Copyright 2026 Maho Browser. All rights reserved.

import {useCallback, useEffect, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';
import { useConfirm } from '../app/components/ui/ConfirmDialog';
import {Plus, Trash2, Loader2, ArrowUp, ArrowDown, ShieldCheck} from 'lucide-react';
import {Button} from '../common/ui/button';
import {Input} from '../common/ui/input';
import {Switch} from '../common/ui/switch';
import {PaneShell, SectionCard} from './shell';
import {classifyMailSettingsFailure, createMailSettingsContentState, type MailSettingsState} from './mail_settings_state';
import type {PaneDefinition} from './models';
import type {MahoSettingsStore} from './store';
import * as api from '../app/api';
import type {ScreenedSender} from '../app/types';

interface MailRule {
  id: string;
  account_id: string;
  name: string;
  conditions_json: string;
  actions_json: string;
  priority: number;
  enabled: boolean;
}

export function MailRulesPane({pane, store}: {pane: PaneDefinition; store: MahoSettingsStore}) {
  const {t} = useTranslation();
  const confirm = useConfirm();
  const handler = store.getHandler();
  const router = store.getCallbackRouter();
  const mountedRef = useRef(true);
  const [rules, setRules] = useState<MailRule[]>([]);
  const [modelState, setModelState] = useState<MailSettingsState<MailRule[]>>({status: 'loading'});
  const [editingRule, setEditingRule] = useState<Partial<MailRule> | null>(null);
  const [error, setError] = useState('');
  const [gatekeeperEnabled, setGatekeeperEnabled] = useState(false);
  const [gatekeeperTab, setGatekeeperTab] = useState<'pending' | 'approved' | 'blocked'>('pending');
  const [screenedSenders, setScreenedSenders] = useState<ScreenedSender[]>([]);
  const [gatekeeperBusy, setGatekeeperBusy] = useState(false);
  const [gatekeeperError, setGatekeeperError] = useState('');


  useEffect(() => {
    // StrictMode mounts, unmounts and mounts again; a ref set false by the first cleanup must come back.
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;

    };
  }, []);

  const hasLoadedRef = useRef(false);

  const loadRules = useCallback(async () => {
    // Only the first load replaces the pane with a spinner; later reloads
    // (after edits or change events) refresh in place.
    if (!hasLoadedRef.current) setModelState({status: 'loading'});
    try {
      const {ok, resultJson, error} = await handler.mailListRules('');
      if (!mountedRef.current) return;
      if (ok) {
        const next = JSON.parse(resultJson) as MailRule[];
        hasLoadedRef.current = true;
        setRules(next);
        setModelState(createMailSettingsContentState(next));
      } else {
        setModelState(classifyMailSettingsFailure(error ?? {message: resultJson}, t('mailSettings.rules.loadFailed')));
      }
    } catch {
      if (!mountedRef.current) return;
      setModelState({status: 'error', message: t('mailSettings.rules.loadFailed')});
    }
  }, [handler, t]);

  const loadGatekeeper = useCallback(async (tab: 'pending' | 'approved' | 'blocked') => {
    try {
      const [enabledVal, list] = await Promise.all([
        api.getAppSetting('mail.gatekeeper_enabled').catch(() => 'false'),
        api.listScreenedSenders(undefined, tab).catch(() => [] as ScreenedSender[]),
      ]);
      if (!mountedRef.current) return;
      setGatekeeperEnabled(enabledVal === 'true' || enabledVal === '1');
      setScreenedSenders(Array.isArray(list) ? list : []);
    } catch {
      // Optional in partial test harnesses without Gatekeeper transport.
    }
  }, []);

  useEffect(() => {
    void loadRules();
  }, [loadRules]);

  useEffect(() => {
    void loadGatekeeper(gatekeeperTab);
  }, [loadGatekeeper, gatekeeperTab]);

  const handleToggleGatekeeper = async (checked: boolean) => {
    const prev = gatekeeperEnabled;
    setGatekeeperEnabled(checked);
    setGatekeeperError('');
    try {
      await api.setGatekeeperEnabled(checked);
    } catch {
      if (mountedRef.current) {
        setGatekeeperEnabled(prev);
        setGatekeeperError(t('gatekeeper.toggleFailed'));
      }
    }
  };

  const handleScreenedAction = async (
    sender: ScreenedSender,
    action: 'approve' | 'block' | 'unblock',
  ) => {
    setGatekeeperBusy(true);
    setGatekeeperError('');
    try {
      if (action === 'approve') {
        await api.approveSender(sender.account_id, sender.sender_email);
      } else if (action === 'block') {
        await api.blockSender(sender.account_id, sender.sender_email, true);
      } else {
        await api.unblockSender(sender.account_id, sender.sender_email);
      }
      await loadGatekeeper(gatekeeperTab);
    } catch {
      if (mountedRef.current) setGatekeeperError(t('gatekeeper.loadFailed'));
    } finally {
      if (mountedRef.current) setGatekeeperBusy(false);
    }
  };

  useEffect(() => {
    const listenerId = router.onMailRulesChanged.addListener(() => {
      void loadRules();
    });
    return () => {
      router.removeListener(listenerId);
    };
  }, [router, loadRules]);

  const saveRule = async () => {
    if (!editingRule?.name || !editingRule?.conditions_json || !editingRule?.actions_json) {
      setError(t('mailSettings.rules.fillRequired'));
      return;
    }
    const {ok, error: err} = await handler.mailUpsertRule(JSON.stringify(editingRule));
    if (ok) {
      setEditingRule(null);
      setError('');
      void loadRules();
    } else {
      setError(err || t('mailSettings.rules.saveFailed'));
    }
  };

  const deleteRule = async (rule: MailRule) => {
    if (!(await confirm({title: t('mailSettings.rules.deleteConfirmTitle', {name: rule.name}), message: t('mailSettings.rules.cannotUndo'), confirmLabel: t('mailSettings.rules.deleteRule'), danger: true}))) return;
    const {ok} = await handler.mailDeleteRule(rule.id);
    if (ok) {
      setError('');
      void loadRules();
    } else {
      setError(t('mailSettings.rules.deleteFailed'));
    }
  };

  const moveRule = async (index: number, direction: 'up' | 'down') => {
    const newRules = [...rules];
    const targetIndex = direction === 'up' ? index - 1 : index + 1;
    if (targetIndex < 0 || targetIndex >= rules.length) return;
    const temp = newRules[index]!;
    newRules[index] = newRules[targetIndex]!;
    newRules[targetIndex] = temp;
    const ruleIds = newRules.map(r => r.id);
    const {ok} = await handler.mailReorderRules('', JSON.stringify(ruleIds));
    if (ok) {
      setError('');
      void loadRules();
    } else {
      setError(t('mailSettings.rules.reorderFailed'));
    }
  };

  return (
    <PaneShell pane={pane}>
      <div data-mail-settings-state={modelState.status}>
      {modelState.status === 'loading' ? (
        <p className="py-4 text-center text-sm text-muted-foreground"><Loader2 className="mr-2 inline size-4 animate-spin" />{t('mailSettings.rules.loading')}</p>
      ) : modelState.status === 'unavailable' || modelState.status === 'error' ? (
        <div className="flex flex-wrap items-center justify-between gap-3 p-4 text-sm text-muted-foreground"><span>{modelState.message}</span><Button type="button" size="sm" variant="outline" onClick={() => { void loadRules(); }}>{t('mailSettings.common.retry')}</Button></div>
      ) : (
        <div className="space-y-6">
          <SectionCard
            title={t('gatekeeper.title')}
            description={t('gatekeeper.description')}
          >
            {gatekeeperError && <p className="px-4 pt-3 text-xs text-destructive">{gatekeeperError}</p>}
            <div className="flex items-center justify-between border-b border-border p-4">
              <div className="flex items-start gap-2.5">
                <ShieldCheck className="mt-0.5 size-4 shrink-0 text-primary" aria-hidden="true" />
                <div>
                  <h4 className="text-sm font-semibold">{t('gatekeeper.enableLabel')}</h4>
                  <p className="text-xs text-muted-foreground">{t('gatekeeper.enableDescription')}</p>
                </div>
              </div>
              <Switch
                aria-label={t('gatekeeper.enableLabel')}
                checked={gatekeeperEnabled}
                onCheckedChange={(checked) => void handleToggleGatekeeper(checked)}
              />
            </div>
            <div className="flex items-center gap-1 border-b border-border px-4 py-2">
              {(['pending', 'approved', 'blocked'] as const).map((tab) => (
                <button
                  key={tab}
                  type="button"
                  onClick={() => setGatekeeperTab(tab)}
                  aria-pressed={gatekeeperTab === tab}
                  className={`rounded-md px-2.5 py-1 text-xs font-medium transition-colors ${
                    gatekeeperTab === tab
                      ? 'bg-accent text-foreground'
                      : 'text-muted-foreground hover:bg-surface-hover hover:text-foreground'
                  }`}
                >
                  {t(`gatekeeper.${tab}Tab`)}
                </button>
              ))}
            </div>
            <div className="max-h-60 divide-y divide-border overflow-y-auto">
              {screenedSenders.map((sender) => (
                <div
                  key={`${sender.account_id}:${sender.sender_email}`}
                  className="flex items-center justify-between gap-3 px-4 py-2.5 text-sm"
                >
                  <div className="min-w-0 flex-1">
                    <p className="truncate font-medium text-foreground">
                      {sender.sender_name || sender.sender_email}
                    </p>
                    <p className="truncate text-xs text-muted-foreground">{sender.sender_email}</p>
                  </div>
                  <div className="flex shrink-0 items-center gap-1.5">
                    {gatekeeperTab !== 'approved' && (
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        disabled={gatekeeperBusy}
                        onClick={() => void handleScreenedAction(sender, gatekeeperTab === 'blocked' ? 'unblock' : 'approve')}
                      >
                        {gatekeeperTab === 'blocked' ? t('gatekeeper.unblock') : t('gatekeeper.approve')}
                      </Button>
                    )}
                    {gatekeeperTab !== 'blocked' && (
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        disabled={gatekeeperBusy}
                        className="text-destructive hover:bg-destructive/10"
                        onClick={() => void handleScreenedAction(sender, 'block')}
                      >
                        {t('gatekeeper.block')}
                      </Button>
                    )}
                  </div>
                </div>
              ))}
              {screenedSenders.length === 0 && (
                <p className="p-4 text-center text-xs text-muted-foreground">{t('gatekeeper.empty')}</p>
              )}
            </div>
          </SectionCard>

          <SectionCard
            title={t('mailSettings.rules.title')}
            description={t('mailSettings.rules.description')}
            action={
              <Button onClick={() => setEditingRule({name: '', conditions_json: '{}', actions_json: '{}', enabled: true, account_id: ''})}>
                <Plus className="mr-2 size-4" /> {t('mailSettings.rules.addRule')}
              </Button>
            }
          >
            {error && <p className="p-4 text-sm text-destructive">{error}</p>}

            <div className="divide-y divide-border">
              {rules.map((rule, idx) => (
                <div key={rule.id} className="flex items-center justify-between p-4">
                  <div>
                    <h4 className="font-semibold text-sm">{rule.name} {!rule.enabled && <span className="text-xs text-muted-foreground font-normal">{t('mailSettings.rules.disabledSuffix')}</span>}</h4>
                    <p className="mt-1 text-xs text-muted-foreground">{t('mailSettings.rules.priority', {priority: idx + 1})}</p>
                  </div>
                  <div className="flex gap-2">
                    <Button variant="outline" size="sm" aria-label={t('mailSettings.rules.moveUp', {name: rule.name})} disabled={idx === 0} onClick={() => moveRule(idx, 'up')}>
                      <ArrowUp className="size-3.5" aria-hidden="true" />
                    </Button>
                    <Button variant="outline" size="sm" aria-label={t('mailSettings.rules.moveDown', {name: rule.name})} disabled={idx === rules.length - 1} onClick={() => moveRule(idx, 'down')}>
                      <ArrowDown className="size-3.5" aria-hidden="true" />
                    </Button>
                    <Button variant="outline" size="sm" aria-label={t('mailSettings.rules.deleteRuleNamed', {name: rule.name})} className="text-destructive hover:bg-destructive/10" onClick={() => deleteRule(rule)}>
                      <Trash2 className="size-3.5" aria-hidden="true" />
                    </Button>
                  </div>
                </div>
              ))}
              {rules.length === 0 && (
                <p className="p-4 text-center text-sm text-muted-foreground">{t('mailSettings.rules.empty')}</p>
              )}
            </div>
          </SectionCard>

          {editingRule && (
            <SectionCard title={editingRule.id ? t('mailSettings.rules.editRule') : t('mailSettings.rules.newRule')}>
              <div className="space-y-4 p-4">
                <div className="grid gap-2">
                  <label className="text-xs font-medium" htmlFor="mail-rule-name">{t('mailSettings.rules.ruleName')}</label>
                  <Input id="mail-rule-name" value={editingRule.name || ''} onChange={(e) => setEditingRule({...editingRule, name: e.target.value})} placeholder={t('mailSettings.rules.ruleNamePlaceholder')} />
                </div>
                <div className="grid gap-2">
                  <label className="text-xs font-medium" htmlFor="mail-rule-conditions">{t('mailSettings.rules.conditions')}</label>
                  <Input id="mail-rule-conditions" value={editingRule.conditions_json || ''} onChange={(e) => setEditingRule({...editingRule, conditions_json: e.target.value})} />
                </div>
                <div className="grid gap-2">
                  <label className="text-xs font-medium" htmlFor="mail-rule-actions">{t('mailSettings.rules.actions')}</label>
                  <Input id="mail-rule-actions" value={editingRule.actions_json || ''} onChange={(e) => setEditingRule({...editingRule, actions_json: e.target.value})} />
                </div>
                <div className="flex items-center gap-2">
                  <input type="checkbox" checked={editingRule.enabled || false} onChange={(e) => setEditingRule({...editingRule, enabled: e.target.checked})} id="is-enabled-rule" className="rounded border-border bg-background" />
                  <label htmlFor="is-enabled-rule" className="text-xs font-medium select-none pointer-coarse:flex pointer-coarse:min-h-11 pointer-coarse:items-center">{t('mailSettings.rules.enabled')}</label>
                </div>
                <div className="flex gap-2 justify-end">
                  <Button variant="outline" onClick={() => { setEditingRule(null); setError(''); }}>{t('common.cancel')}</Button>
                  <Button onClick={saveRule}>{t('common.save')}</Button>
                </div>
              </div>
            </SectionCard>
          )}
        </div>
      )}
      </div>
    </PaneShell>
  );
}
