// Copyright 2026 Maho Browser. All rights reserved.

import {useCallback, useEffect, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';
import { useConfirm } from '../app/components/ui/ConfirmDialog';
import {Plus, Trash2, Loader2, ArrowUp, ArrowDown, Pencil, ShieldCheck, X} from 'lucide-react';
import {Button} from '../common/ui/button';
import {Input} from '../common/ui/input';
import {Select, SelectContent, SelectItem, SelectTrigger, SelectValue} from '../common/ui/select';
import {Switch} from '../common/ui/switch';
import {PaneShell, SectionCard} from './shell';
import {classifyMailSettingsFailure, createMailSettingsContentState, mailSettingsFailureKey, type MailSettingsState} from './mail_settings_state';
import type {PaneDefinition} from './models';
import type {MahoSettingsStore} from './store';
import * as api from '../app/api';
import type {ScreenedSender} from '../app/types';

// The backend's rule shape (`MailRule` in ferryx-mail organize_api.rs): every condition must
// match, then each action runs in order. Rules belong to one account.
const RULE_FIELDS = ['from', 'to', 'subject', 'body', 'has_attachment'] as const;
const RULE_OPERATORS = ['contains', 'not_contains', 'equals', 'not_equals', 'starts_with', 'ends_with'] as const;
const RULE_ACTIONS = ['move_to_folder', 'mark_read', 'mark_unread', 'add_star', 'remove_star', 'delete'] as const;
const GATEKEEPER_WINDOW_THRESHOLD = 100;
const GATEKEEPER_ROW_HEIGHT = 56;
const GATEKEEPER_VIEWPORT_HEIGHT = 240;
const GATEKEEPER_OVERSCAN = 6;
type RuleField = typeof RULE_FIELDS[number];
type RuleOperator = typeof RULE_OPERATORS[number];
type RuleActionType = typeof RULE_ACTIONS[number];

interface RuleCondition {
  field: string;
  operator: string;
  value: string;
}

interface RuleAction {
  type: string;
  value?: string | null;
}

interface MailRule {
  id: string;
  account_id: string;
  name: string;
  priority: number;
  is_enabled: boolean;
  conditions: RuleCondition[];
  actions: RuleAction[];
  stop_processing: boolean;
}

/** The rule being edited in the form; `id` is set for an existing rule. */
interface RuleDraft {
  id?: string;
  name: string;
  conditions: RuleCondition[];
  actions: RuleAction[];
  is_enabled: boolean;
  stop_processing: boolean;
}

interface RuleAccount {
  id: string;
  email: string;
}

const isOneOf = <T extends string>(values: readonly T[], value: string): value is T =>
  (values as readonly string[]).includes(value);

function newCondition(): RuleCondition {
  return {field: 'from', operator: 'contains', value: ''};
}

function newAction(): RuleAction {
  return {type: 'move_to_folder', value: ''};
}

function parseRules(resultJson: string): MailRule[] | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(resultJson);
  } catch {
    return null;
  }
  if (!Array.isArray(parsed)) return null;
  const rules: MailRule[] = [];
  for (const value of parsed) {
    if (typeof value !== 'object' || value === null) return null;
    const row = value as Record<string, unknown>;
    if (typeof row.id !== 'string' || typeof row.name !== 'string') return null;
    const conditions = Array.isArray(row.conditions) ? row.conditions.filter(
        (c): c is RuleCondition => typeof c === 'object' && c !== null &&
            typeof (c as RuleCondition).field === 'string' &&
            typeof (c as RuleCondition).operator === 'string' &&
            typeof (c as RuleCondition).value === 'string') : [];
    const actions = Array.isArray(row.actions) ? row.actions.filter(
        (a): a is RuleAction => typeof a === 'object' && a !== null && typeof (a as RuleAction).type === 'string') : [];
    rules.push({
      id: row.id,
      account_id: typeof row.account_id === 'string' ? row.account_id : '',
      name: row.name,
      priority: typeof row.priority === 'number' ? row.priority : rules.length,
      is_enabled: row.is_enabled !== false,
      conditions,
      actions,
      stop_processing: row.stop_processing === true,
    });
  }
  return rules;
}

function parseAccounts(resultJson: string): RuleAccount[] {
  try {
    const parsed = JSON.parse(resultJson) as unknown;
    if (!Array.isArray(parsed)) return [];
    return parsed.filter((a): a is RuleAccount =>
      typeof a === 'object' && a !== null && typeof (a as RuleAccount).id === 'string' && typeof (a as RuleAccount).email === 'string')
        .map(a => ({id: a.id, email: a.email}));
  } catch {
    return [];
  }
}

export function MailRulesPane({pane, store}: {pane: PaneDefinition; store: MahoSettingsStore}) {
  const {t} = useTranslation();
  const confirm = useConfirm();
  const handler = store.getHandler();
  const router = store.getCallbackRouter();
  const mountedRef = useRef(true);
  const [rules, setRules] = useState<MailRule[]>([]);
  const [modelState, setModelState] = useState<MailSettingsState<MailRule[]>>({status: 'loading'});
  const [accounts, setAccounts] = useState<RuleAccount[] | null>(null);
  const [accountId, setAccountId] = useState('');
  const accountIdRef = useRef('');
  const [folderNames, setFolderNames] = useState<string[]>([]);
  const [draft, setDraft] = useState<RuleDraft | null>(null);
  const [formError, setFormError] = useState('');
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [gatekeeperEnabled, setGatekeeperEnabled] = useState(false);
  const [gatekeeperTab, setGatekeeperTab] = useState<'pending' | 'approved' | 'blocked'>('pending');
  const [screenedSenders, setScreenedSenders] = useState<ScreenedSender[]>([]);
  const [gatekeeperScrollTop, setGatekeeperScrollTop] = useState(0);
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

  // Rules are stored per account, so the pane shows one account's rules at a time.
  const loadRulesFor = useCallback(async (forAccountId: string) => {
    // Only the first load replaces the pane with a spinner; later reloads
    // (after edits or change events) refresh in place.
    if (!hasLoadedRef.current) setModelState({status: 'loading'});
    try {
      const {ok, resultJson, error} = await handler.mailListRules(forAccountId);
      if (!mountedRef.current || forAccountId !== accountIdRef.current) return;
      const next = ok ? parseRules(resultJson) : null;
      if (next) {
        hasLoadedRef.current = true;
        setRules(next);
        setModelState(createMailSettingsContentState(next));
      } else if (!ok) {
        setModelState(classifyMailSettingsFailure(error, t('mailSettings.rules.loadFailed'), t('mailSettings.common.serviceUnavailable')));
      } else {
        setModelState({status: 'error', message: t('mailSettings.rules.loadFailed')});
      }
    } catch {
      if (!mountedRef.current) return;
      setModelState({status: 'error', message: t('mailSettings.rules.loadFailed')});
    }
  }, [handler, t]);

  const selectAccount = useCallback((nextAccountId: string) => {
    accountIdRef.current = nextAccountId;
    setAccountId(nextAccountId);
    setDraft(null);
    setFormError('');
    setError('');
    setFolderNames([]);
    if (!nextAccountId) return;
    api.listFolders(nextAccountId).then(folders => {
      if (mountedRef.current && accountIdRef.current === nextAccountId) {
        setFolderNames(folders.map(folder => folder.name));
      }
    }).catch(() => {
      // Folder names only fill the suggestions; the field still takes any name.
    });
  }, []);

  const accountsLoadedRef = useRef(false);
  const loadRules = useCallback(async () => {
    if (accountsLoadedRef.current && accountIdRef.current) {
      await loadRulesFor(accountIdRef.current);
      return;
    }
    if (!hasLoadedRef.current) setModelState({status: 'loading'});
    try {
      const {ok, resultJson, error} = await handler.mailListAccounts();
      if (!mountedRef.current) return;
      if (!ok) {
        setModelState(classifyMailSettingsFailure(error, t('mailSettings.rules.loadFailed'), t('mailSettings.common.serviceUnavailable')));
        return;
      }
      const options = parseAccounts(resultJson);
      accountsLoadedRef.current = true;
      setAccounts(options);
      const keep = options.some(option => option.id === accountIdRef.current);
      const nextAccountId = keep ? accountIdRef.current : options[0]?.id ?? '';
      if (!keep) selectAccount(nextAccountId);
      if (!nextAccountId) {
        hasLoadedRef.current = true;
        setRules([]);
        setModelState(createMailSettingsContentState([] as MailRule[]));
        return;
      }
      await loadRulesFor(nextAccountId);
    } catch {
      if (!mountedRef.current) return;
      setModelState({status: 'error', message: t('mailSettings.rules.loadFailed')});
    }
  }, [handler, loadRulesFor, selectAccount, t]);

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
    // An added or removed account changes which accounts can hold rules.
    const accountsListenerId = router.onMailAccountsChanged.addListener(() => {
      accountsLoadedRef.current = false;
      void loadRules();
    });
    return () => {
      router.removeListener(listenerId);
      router.removeListener(accountsListenerId);
    };
  }, [router, loadRules]);

  const ruleProblem = (rule: RuleDraft): string | null => {
    if (!rule.name.trim()) return 'mailSettings.rules.fillRequired';
    const conditions = rule.conditions.filter(c => c.field === 'has_attachment' || c.value.trim());
    if (conditions.length === 0) return 'mailSettings.rules.needCondition';
    if (rule.actions.length === 0) return 'mailSettings.rules.needAction';
    if (rule.actions.some(a => a.type === 'move_to_folder' && !(a.value ?? '').trim())) return 'mailSettings.rules.needFolder';
    return null;
  };

  const saveRule = async () => {
    if (!draft || saving) return;
    const problem = ruleProblem(draft);
    if (problem) {
      setFormError(t(problem));
      return;
    }
    const forAccountId = accountIdRef.current;
    const conditions = draft.conditions
        .filter(c => c.field === 'has_attachment' || c.value.trim())
        .map(c => c.field === 'has_attachment' ? {...c, operator: 'equals'} : {...c, value: c.value.trim()});
    const actions = draft.actions.map(a => a.type === 'move_to_folder' ? {type: a.type, value: (a.value ?? '').trim()} : {type: a.type, value: null});
    const body = {name: draft.name.trim(), conditions, actions, stop_processing: draft.stop_processing};
    setSaving(true);
    setFormError('');
    try {
      let saved = await handler.mailUpsertRule(JSON.stringify(
          draft.id ? {id: draft.id, ...body, is_enabled: draft.is_enabled} : {account_id: forAccountId, ...body}));
      // A new rule starts enabled; switch it off right away when the form says so.
      if (saved.ok && !draft.id && !draft.is_enabled) {
        const createdId = parseRules(`[${saved.resultJson}]`)?.[0]?.id;
        if (createdId) saved = await handler.mailUpsertRule(JSON.stringify({id: createdId, is_enabled: false}));
      }
      if (!mountedRef.current) return;
      if (saved.ok) {
        setDraft(null);
        setError('');
        void loadRulesFor(forAccountId);
      } else {
        setFormError(t(mailSettingsFailureKey(saved.error, 'mailSettings.rules.saveFailed')));
      }
    } catch {
      if (mountedRef.current) setFormError(t('mailSettings.rules.saveFailed'));
    } finally {
      if (mountedRef.current) setSaving(false);
    }
  };

  const deleteRule = async (rule: MailRule) => {
    if (!(await confirm({title: t('mailSettings.rules.deleteConfirmTitle', {name: rule.name}), message: t('mailSettings.rules.cannotUndo'), confirmLabel: t('mailSettings.rules.deleteRule'), danger: true}))) return;
    const {ok} = await handler.mailDeleteRule(rule.id);
    if (ok) {
      setError('');
      if (draft?.id === rule.id) setDraft(null);
      void loadRulesFor(accountIdRef.current);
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
    const {ok} = await handler.mailReorderRules(accountIdRef.current, JSON.stringify(ruleIds));
    if (ok) {
      setError('');
      void loadRulesFor(accountIdRef.current);
    } else {
      setError(t('mailSettings.rules.reorderFailed'));
    }
  };

  const fieldLabel = (field: string) => isOneOf(RULE_FIELDS, field) ? t(`mailSettings.rules.fields.${field}`) : field;
  const operatorLabel = (operator: string) => isOneOf(RULE_OPERATORS, operator) ? t(`mailSettings.rules.operators.${operator}`) : operator;
  const actionLabel = (type: string) => isOneOf(RULE_ACTIONS, type) ? t(`mailSettings.rules.actionTypes.${type}`) : type;
  const describeRule = (rule: MailRule): string => {
    const conditions = rule.conditions.map(c => c.field === 'has_attachment'
      ? (c.value === 'true' ? t('mailSettings.rules.hasAttachmentYes') : t('mailSettings.rules.hasAttachmentNo'))
      : `${fieldLabel(c.field)} ${operatorLabel(c.operator)} “${c.value}”`).join(', ');
    const actions = rule.actions.map(a => a.type === 'move_to_folder' ? `${actionLabel(a.type)} “${a.value ?? ''}”` : actionLabel(a.type)).join(', ');
    return t('mailSettings.rules.summary', {conditions, actions});
  };

  const updateDraft = (patch: Partial<RuleDraft>) => {
    setFormError('');
    setDraft(current => current ? {...current, ...patch} : current);
  };
  const updateCondition = (index: number, patch: Partial<RuleCondition>) => {
    if (!draft) return;
    updateDraft({conditions: draft.conditions.map((c, i) => i === index ? {...c, ...patch} : c)});
  };
  const updateAction = (index: number, patch: Partial<RuleAction>) => {
    if (!draft) return;
    updateDraft({actions: draft.actions.map((a, i) => i === index ? {...a, ...patch} : a)});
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
                  onClick={() => {
                    setGatekeeperTab(tab);
                    setGatekeeperScrollTop(0);
                  }}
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
            {(() => {
              const useWindow = screenedSenders.length > GATEKEEPER_WINDOW_THRESHOLD;
              const startIdx = useWindow
                ? Math.max(0, Math.floor(gatekeeperScrollTop / GATEKEEPER_ROW_HEIGHT) - GATEKEEPER_OVERSCAN)
                : 0;
              const visibleCount = Math.ceil(GATEKEEPER_VIEWPORT_HEIGHT / GATEKEEPER_ROW_HEIGHT) + GATEKEEPER_OVERSCAN * 2;
              const endIdx = useWindow
                ? Math.min(screenedSenders.length, startIdx + visibleCount)
                : screenedSenders.length;
              const visibleSenders = useWindow ? screenedSenders.slice(startIdx, endIdx) : screenedSenders;
              const topSpacer = useWindow ? startIdx * GATEKEEPER_ROW_HEIGHT : 0;
              const bottomSpacer = useWindow ? Math.max(0, (screenedSenders.length - endIdx) * GATEKEEPER_ROW_HEIGHT) : 0;

              return (
                <div
                  className="max-h-60 divide-y divide-border overflow-y-auto"
                  data-windowed-gatekeeper={useWindow ? 'true' : undefined}
                  onScroll={useWindow ? (e) => setGatekeeperScrollTop(e.currentTarget.scrollTop) : undefined}
                >
                  {topSpacer > 0 && <div aria-hidden="true" style={{height: topSpacer}} />}
                  {visibleSenders.map((sender) => (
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
                  {bottomSpacer > 0 && <div aria-hidden="true" style={{height: bottomSpacer}} />}
                  {screenedSenders.length === 0 && (
                    <p className="p-4 text-center text-xs text-muted-foreground">{t('gatekeeper.empty')}</p>
                  )}
                </div>
              );
            })()}
          </SectionCard>

          <SectionCard
            title={t('mailSettings.rules.title')}
            description={t('mailSettings.rules.description')}
            action={accountId ? (
              <Button
                type="button"
                disabled={draft !== null}
                onClick={() => {
                  setFormError('');
                  setDraft({name: '', conditions: [newCondition()], actions: [newAction()], is_enabled: true, stop_processing: false});
                }}>
                <Plus className="size-4" aria-hidden="true" /> {t('mailSettings.rules.addRule')}
              </Button>
            ) : undefined}
          >
            {accounts && accounts.length > 1 ? (
              <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border p-4">
                <label htmlFor="mail-rules-account" className="text-sm font-medium">{t('mailSettings.rules.account')}</label>
                <Select value={accountId} onValueChange={(next) => { selectAccount(next); void loadRulesFor(next); }}>
                  <SelectTrigger id="mail-rules-account" className="w-full sm:w-[260px]">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {accounts.map(account => <SelectItem key={account.id} value={account.id}>{account.email}</SelectItem>)}
                  </SelectContent>
                </Select>
              </div>
            ) : null}
            {error && <p className="p-4 text-sm text-destructive" role="alert">{error}</p>}

            <div className="divide-y divide-border">
              {rules.map((rule, idx) => (
                <div key={rule.id} className="flex flex-wrap items-center justify-between gap-3 p-4">
                  <div className="min-w-0 flex-1">
                    <h4 className="font-semibold text-sm">{rule.name} {!rule.is_enabled && <span className="text-xs text-muted-foreground font-normal">{t('mailSettings.rules.disabledSuffix')}</span>}</h4>
                    <p className="mt-1 text-xs text-muted-foreground">{describeRule(rule)}</p>
                  </div>
                  <div className="flex shrink-0 gap-2">
                    <Button variant="outline" size="sm" aria-label={t('mailSettings.rules.editRuleNamed', {name: rule.name})} disabled={draft !== null} onClick={() => {
                      setFormError('');
                      setDraft({
                        id: rule.id,
                        name: rule.name,
                        conditions: rule.conditions.length > 0 ? rule.conditions.map(c => ({...c})) : [newCondition()],
                        actions: rule.actions.length > 0 ? rule.actions.map(a => ({type: a.type, value: a.value ?? ''})) : [newAction()],
                        is_enabled: rule.is_enabled,
                        stop_processing: rule.stop_processing,
                      });
                    }}>
                      <Pencil className="size-3.5" aria-hidden="true" />
                    </Button>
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
                <p className="p-4 text-center text-sm text-muted-foreground">
                  {accountId ? t('mailSettings.rules.empty') : t('mailSettings.rules.noAccounts')}
                </p>
              )}
            </div>
          </SectionCard>

          {draft && (
            <SectionCard title={draft.id ? t('mailSettings.rules.editRule') : t('mailSettings.rules.newRule')}>
              <div className="space-y-5 p-4">
                <div className="grid gap-2">
                  <label className="text-xs font-medium" htmlFor="mail-rule-name">{t('mailSettings.rules.ruleName')}</label>
                  <Input id="mail-rule-name" value={draft.name} onChange={(e) => updateDraft({name: e.target.value})} placeholder={t('mailSettings.rules.ruleNamePlaceholder')} />
                </div>

                <fieldset className="grid gap-2">
                  <legend className="mb-2 text-xs font-medium">{t('mailSettings.rules.conditions')}</legend>
                  {draft.conditions.map((condition, index) => (
                    <div key={index} className="flex flex-wrap items-center gap-2">
                      <Select value={condition.field} onValueChange={(field) => updateCondition(index, field === 'has_attachment' ? {field, operator: 'equals', value: 'true'} : {field, value: condition.field === 'has_attachment' ? '' : condition.value})}>
                        <SelectTrigger className="w-full sm:w-[150px]" aria-label={t('mailSettings.rules.fieldLabel', {number: index + 1})}>
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          {RULE_FIELDS.map((field: RuleField) => <SelectItem key={field} value={field}>{fieldLabel(field)}</SelectItem>)}
                        </SelectContent>
                      </Select>
                      {condition.field === 'has_attachment' ? (
                        <Select value={condition.value === 'false' ? 'false' : 'true'} onValueChange={(value) => updateCondition(index, {value})}>
                          <SelectTrigger className="w-full sm:w-[200px]" aria-label={t('mailSettings.rules.valueLabel', {number: index + 1})}>
                            <SelectValue />
                          </SelectTrigger>
                          <SelectContent>
                            <SelectItem value="true">{t('mailSettings.rules.hasAttachmentYes')}</SelectItem>
                            <SelectItem value="false">{t('mailSettings.rules.hasAttachmentNo')}</SelectItem>
                          </SelectContent>
                        </Select>
                      ) : (
                        <>
                          <Select value={isOneOf(RULE_OPERATORS, condition.operator) ? condition.operator : 'contains'} onValueChange={(operator) => updateCondition(index, {operator})}>
                            <SelectTrigger className="w-full sm:w-[170px]" aria-label={t('mailSettings.rules.operatorLabel', {number: index + 1})}>
                              <SelectValue />
                            </SelectTrigger>
                            <SelectContent>
                              {RULE_OPERATORS.map((operator: RuleOperator) => <SelectItem key={operator} value={operator}>{operatorLabel(operator)}</SelectItem>)}
                            </SelectContent>
                          </Select>
                          <Input
                            className="min-w-0 flex-1 basis-40 pointer-coarse:h-11"
                            aria-label={t('mailSettings.rules.valueLabel', {number: index + 1})}
                            placeholder={t('mailSettings.rules.valuePlaceholder')}
                            value={condition.value}
                            onChange={(e) => updateCondition(index, {value: e.target.value})}
                          />
                        </>
                      )}
                      <Button type="button" variant="ghost" size="icon" className="size-9 shrink-0 pointer-coarse:size-11" aria-label={t('mailSettings.rules.removeCondition', {number: index + 1})} disabled={draft.conditions.length === 1} onClick={() => updateDraft({conditions: draft.conditions.filter((_, i) => i !== index)})}>
                        <X aria-hidden="true" />
                      </Button>
                    </div>
                  ))}
                  <Button type="button" variant="ghost" size="sm" className="w-fit" onClick={() => updateDraft({conditions: [...draft.conditions, newCondition()]})}>
                    <Plus aria-hidden="true" /> {t('mailSettings.rules.addCondition')}
                  </Button>
                </fieldset>

                <fieldset className="grid gap-2">
                  <legend className="mb-2 text-xs font-medium">{t('mailSettings.rules.actions')}</legend>
                  {draft.actions.map((action, index) => (
                    <div key={index} className="flex flex-wrap items-center gap-2">
                      <Select value={action.type} onValueChange={(type) => updateAction(index, {type, value: type === 'move_to_folder' ? action.value ?? '' : null})}>
                        <SelectTrigger className="w-full sm:w-[200px]" aria-label={t('mailSettings.rules.actionLabel', {number: index + 1})}>
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          {RULE_ACTIONS.map((type: RuleActionType) => <SelectItem key={type} value={type}>{actionLabel(type)}</SelectItem>)}
                        </SelectContent>
                      </Select>
                      {action.type === 'move_to_folder' ? (
                        <Input
                          className="min-w-0 flex-1 basis-40 pointer-coarse:h-11"
                          aria-label={t('mailSettings.rules.folderLabel', {number: index + 1})}
                          placeholder={t('mailSettings.rules.folderPlaceholder')}
                          list="mail-rule-folders"
                          value={action.value ?? ''}
                          onChange={(e) => updateAction(index, {value: e.target.value})}
                        />
                      ) : <span className="flex-1" />}
                      <Button type="button" variant="ghost" size="icon" className="size-9 shrink-0 pointer-coarse:size-11" aria-label={t('mailSettings.rules.removeAction', {number: index + 1})} disabled={draft.actions.length === 1} onClick={() => updateDraft({actions: draft.actions.filter((_, i) => i !== index)})}>
                        <X aria-hidden="true" />
                      </Button>
                    </div>
                  ))}
                  <datalist id="mail-rule-folders">
                    {folderNames.map(name => <option key={name} value={name} />)}
                  </datalist>
                  <Button type="button" variant="ghost" size="sm" className="w-fit" onClick={() => updateDraft({actions: [...draft.actions, newAction()]})}>
                    <Plus aria-hidden="true" /> {t('mailSettings.rules.addAction')}
                  </Button>
                </fieldset>

                <div className="grid gap-1">
                  <label className="flex min-h-6 items-center gap-2 text-xs font-medium select-none pointer-coarse:min-h-11">
                    <input type="checkbox" checked={draft.is_enabled} onChange={(e) => updateDraft({is_enabled: e.target.checked})} className="size-4 rounded border-border bg-background" />
                    {t('mailSettings.rules.enabled')}
                  </label>
                  <label className="flex min-h-6 items-center gap-2 text-xs font-medium select-none pointer-coarse:min-h-11">
                    <input type="checkbox" checked={draft.stop_processing} onChange={(e) => updateDraft({stop_processing: e.target.checked})} className="size-4 rounded border-border bg-background" />
                    {t('mailSettings.rules.stopProcessing')}
                  </label>
                </div>

                {formError && <p className="text-sm text-destructive" role="alert">{formError}</p>}
                <div className="flex gap-2 justify-end">
                  <Button type="button" variant="outline" disabled={saving} onClick={() => { setDraft(null); setFormError(''); }}>{t('common.cancel')}</Button>
                  <Button type="button" disabled={saving} onClick={() => { void saveRule(); }}>
                    {saving ? <Loader2 className="animate-spin" aria-hidden="true" /> : null}
                    {t('common.save')}
                  </Button>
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
