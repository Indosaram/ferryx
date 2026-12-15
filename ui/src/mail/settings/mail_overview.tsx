// Copyright 2026 Maho Browser. All rights reserved.

// The top-level Mail pane. Mail used to live inside the Features pane, which
// buried the enable toggle two levels away from the sidebar. This pane is a
// first-class navigation entry that owns the Mail on/off switch, the AI read
// permission, notification and sync preferences, and the entry point into
// account management.
//
// Prefs are split across two backends by ownership:
//   * mail.enabled / ai.mail_read_allowed  -> SettingValue rows on the store.
//   * notifications / badge / sync interval -> mail helper behavior prefs.
// Behavior prefs are only reachable while Mail is enabled, so this pane renders
// them behind the same gate the sidebar uses.

import {useCallback, useEffect, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';

import {Button} from '../common/ui/button';
import {ArrowUpRight, Loader2} from 'lucide-react';
import type {SettingValue} from './models';
import {MailBehaviorUpdateStatus, MailNotificationPermission} from './models';
import type {PaneDefinition} from './models';
import {
  AiMailReadConsentSetting,
  ManagedSettingRow,
  PaneShell,
  SectionCard,
  SelectShell,
  Toggle,
} from './shell';
import {
  DEFAULT_BEHAVIOR_PREFS,
  parseBehaviorSnapshot,
  SYNC_INTERVAL_OPTIONS,
  type BehaviorPrefs,
  type NotificationPreview,
} from './mail_behavior_prefs';
import {
  classifyMailSettingsFailure,
  type MailSettingsState,
} from './mail_settings_state';
import type {MahoSettingsStore} from './store';

export 
const NOTIFICATION_PREVIEW_OPTIONS: Array<{
  value: NotificationPreview;
  label: string;
  description: string;
  labelKey: string;
  descriptionKey: string;
}> = [
  {
    value: 'sender_subject',
    label: 'Sender and subject',
    description: 'Show who sent the message and what it is about.',
    labelKey: 'mailSettings.overview.preview.senderSubject',
    descriptionKey: 'mailSettings.overview.preview.senderSubjectDescription',
  },
  {
    value: 'sender_only',
    label: 'Sender only',
    description: 'Show the sender and hide the subject line.',
    labelKey: 'mailSettings.overview.preview.senderOnly',
    descriptionKey: 'mailSettings.overview.preview.senderOnlyDescription',
  },
  {
    value: 'generic',
    label: 'Generic',
    description: 'Show only that new mail arrived.',
    labelKey: 'mailSettings.overview.preview.generic',
    descriptionKey: 'mailSettings.overview.preview.genericDescription',
  },
];

function settingIsEnabled(settings: readonly SettingValue[], key: string): boolean {
  return settings.some(setting => setting.key === key && setting.value === 'true');
}

function settingExists(settings: readonly SettingValue[], key: string): boolean {
  return settings.some(setting => setting.key === key);
}

export function MailPane(
    {pane, settings, store, onOpenPane, onSettingSaved}: {
      pane: PaneDefinition;
      /** Null while the settings are still being read. */
      settings: readonly SettingValue[] | null;
      store: MahoSettingsStore;
      /** Shows another Mail settings pane, e.g. `mail-accounts`. */
      onOpenPane?: (key: string) => void;
      /** Tells the owner of `settings` that a switch was saved. */
      onSettingSaved?: (key: string, value: string) => void;
    }) {
  const {t} = useTranslation();
  const savedMailEnabled = settings !== null && settingIsEnabled(settings, 'mail.enabled');
  // The switch moves at once and returns to the saved value if the save fails.
  const [mailEnabled, setMailEnabled] = useState(savedMailEnabled);
  const [enableError, setEnableError] = useState('');
  useEffect(() => {
    setMailEnabled(savedMailEnabled);
  }, [savedMailEnabled]);

  if (settings === null) {
    return (
      <PaneShell pane={pane}>
        <div
          className="flex items-center gap-3 rounded-xl border border-border/60 bg-card/60 px-6 py-6 text-sm text-muted-foreground"
          data-mail-pane="overview"
          role="status">
          <Loader2 aria-hidden="true" className="size-4 animate-spin" />
          {t('mailSettings.overview.loadingSettings')}
        </div>
      </PaneShell>
    );
  }

  const mailReadAllowed = settingIsEnabled(settings, 'ai.mail_read_allowed');
  const hasMailReadSetting = settingExists(settings, 'ai.mail_read_allowed');

  return (
    <PaneShell pane={pane}>
      <div className="space-y-6" data-mail-pane="overview">
        <SectionCard
          title={t('mailSettings.overview.mailTitle')}
          description={t('mailSettings.overview.mailDescription')}>
          <ManagedSettingRow
            title={t('mailSettings.overview.enableMail')}
            description={t('mailSettings.overview.enableMailDescription')}>
            <div className="flex flex-col items-end gap-2">
              <Toggle
                enabled={mailEnabled}
                label={t('mailSettings.overview.enableMail')}
                onToggle={async next => {
                  const value = next ? 'true' : 'false';
                  setEnableError('');
                  setMailEnabled(next);
                  let saved = false;
                  try {
                    saved = await store.commitSettingValue('mail.enabled', value);
                  } catch {
                    saved = false;
                  }
                  if (saved) {
                    onSettingSaved?.('mail.enabled', value);
                  } else {
                    setMailEnabled(savedMailEnabled);
                    setEnableError(t('mailSettings.overview.enableSaveError'));
                  }
                }}
              />
              {enableError ? (
                <p className="max-w-72 text-right text-xs text-destructive" role="alert">{enableError}</p>
              ) : null}
            </div>
          </ManagedSettingRow>
          <ManagedSettingRow
            title={t('mailSettings.overview.accountsTitle')}
            description={t('mailSettings.overview.accountsDescription')}>
            <Button
              disabled={!mailEnabled}
              type="button"
              variant="outline"
              onClick={() => onOpenPane?.('mail-accounts')}>
              {t('mailSettings.overview.manageAccounts')}
              <ArrowUpRight aria-hidden="true" className="size-4 shrink-0" />
            </Button>
          </ManagedSettingRow>
        </SectionCard>

        <SectionCard
          title={t('mailSettings.overview.permissionsTitle')}
          description={t('mailSettings.overview.permissionsDescription')}>
          {hasMailReadSetting ? (
            <AiMailReadConsentSetting
              allowed={mailReadAllowed}
              onSave={async allowed => {
                const value = allowed ? 'true' : 'false';
                const saved = await store.commitSettingValue('ai.mail_read_allowed', value);
                if (saved) onSettingSaved?.('ai.mail_read_allowed', value);
                return saved;
              }}
            />
          ) : (
            <ManagedSettingRow
              title={t('mailSettings.aiRead.title')}
              description={t('mailSettings.overview.aiReadMissing')} />
          )}
        </SectionCard>

        {mailEnabled ? (
          <MailDeliverySection store={store} />
        ) : (
          <SectionCard
            title={t('mailSettings.overview.notificationsTitle')}
            description={t('mailSettings.overview.availableOnceEnabled')}>
            <ManagedSettingRow
              title={t('mailSettings.overview.pausedTitle')}
              description={t('mailSettings.overview.pausedDescription')} />
          </SectionCard>
        )}
      </div>
    </PaneShell>
  );
}

// Notification, badge, and sync rows backed by the mail helper's behavior
// prefs. This pane is their only home; the behavior pane links here. Mutations
// are optimistic with revision-checked reconciliation.
function MailDeliverySection({store}: {store: MahoSettingsStore}) {
  const {t} = useTranslation();
  const handler = store.getHandler();
  const router = store.getCallbackRouter();
  const mountedRef = useRef(true);
  const pendingKeysRef = useRef(new Set<keyof BehaviorPrefs>());
  const commitChainRef = useRef<Promise<void>>(Promise.resolve());
  const loadSequenceRef = useRef(0);
  const [prefs, setPrefs] = useState<BehaviorPrefs>(DEFAULT_BEHAVIOR_PREFS);
  const prefsRef = useRef(prefs);
  const [modelState, setModelState] =
      useState<MailSettingsState<BehaviorPrefs>>({status: 'loading'});
  const [error, setError] = useState('');
  const [notificationPermission, setNotificationPermission] =
      useState(MailNotificationPermission.kUnsupported);

  useEffect(() => {
    // StrictMode mounts, unmounts and mounts again; a ref set false by the first cleanup must come back.
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadPrefs = useCallback(async () => {
    const sequence = ++loadSequenceRef.current;
    if (prefsRef.current.revision === 0) {
      setModelState({status: 'loading'});
    }
    try {
      const {ok, snapshot} = await handler.mailGetBehaviorPrefs();
      if (!mountedRef.current || sequence !== loadSequenceRef.current) return;
      if (!ok || !snapshot) {
        setModelState(classifyMailSettingsFailure(
            {unavailable: true, message: t('mailSettings.common.serviceUnavailable')}, t('mailSettings.overview.loadFailed')));
        return;
      }
      const parsed =
          parseBehaviorSnapshot(snapshot.valueJson, Number(snapshot.revision));
      if (!parsed) {
        setModelState(
            {status: 'error', message: t('mailSettings.overview.loadFailed')});
        return;
      }
      if (pendingKeysRef.current.size > 0 ||
          parsed.revision < prefsRef.current.revision) {
        return;
      }
      prefsRef.current = parsed;
      setPrefs(parsed);
      setNotificationPermission(snapshot.notificationPermission);
      setModelState({status: 'ready', data: parsed});
    } catch {
      if (!mountedRef.current || sequence !== loadSequenceRef.current) return;
      setModelState(classifyMailSettingsFailure(
          null, t('mailSettings.overview.loadFailed')));
    }
  }, [handler, t]);

  useEffect(() => {
    void loadPrefs();
  }, [loadPrefs]);

  useEffect(() => {
    const listenerId =
        router.onMailBehaviorChanged.addListener(() => { void loadPrefs(); });
    return () => {
      router.removeListener(listenerId);
    };
  }, [router, loadPrefs]);

  const updatePref = useCallback(
      (key: keyof BehaviorPrefs, value: string|boolean|number) => {
        const previousValue = prefsRef.current[key];
        const optimistic = {...prefsRef.current, [key]: value} as BehaviorPrefs;
        prefsRef.current = optimistic;
        pendingKeysRef.current.add(key);
        setPrefs(optimistic);
        setModelState({status: 'ready', data: optimistic});
        setError('');

        const rollback = () => {
          const rolledBack = prefsRef.current[key] === value ?
              {...prefsRef.current, [key]: previousValue} as BehaviorPrefs :
              prefsRef.current;
          prefsRef.current = rolledBack;
          setPrefs(rolledBack);
          setError(t('mailSettings.overview.updateFailed'));
        };

        commitChainRef.current = commitChainRef.current.then(async () => {
          try {
            const expectedRevision = prefsRef.current.revision;
            const {result} = await handler.mailSetBehaviorPref(
                BigInt(expectedRevision), key, JSON.stringify(value));
            const parsed = parseBehaviorSnapshot(
                result.snapshot.valueJson, Number(result.snapshot.revision));
            pendingKeysRef.current.delete(key);
            if (!mountedRef.current) return;
            setNotificationPermission(result.snapshot.notificationPermission);
            if (result.status === MailBehaviorUpdateStatus.kConflict) {
              const message =
                  t('mailSettings.common.conflict');
              setError(message);
              if (parsed) {
                prefsRef.current = parsed;
                setPrefs(parsed);
                setModelState({status: 'conflict', data: parsed, message});
              }
              return;
            }
            if (result.status !== MailBehaviorUpdateStatus.kApplied || !parsed) {
              rollback();
              return;
            }
            const reconciled = {...parsed};
            for (const pendingKey of pendingKeysRef.current) {
              Object.assign(
                  reconciled, {[pendingKey]: prefsRef.current[pendingKey]});
            }
            prefsRef.current = reconciled;
            setPrefs(reconciled);
            setModelState({status: 'ready', data: reconciled});
          } catch {
            pendingKeysRef.current.delete(key);
            if (mountedRef.current) {
              rollback();
            }
          }
        });
      },
      [handler, t]);

  if (modelState.status === 'loading') {
    return (
      <SectionCard title={t('mailSettings.overview.notificationsTitle')}>
        <div data-mail-settings-state={modelState.status}>
          <ManagedSettingRow
            title={t('mailSettings.overview.loadingTitle')}
            description={t('mailSettings.overview.loadingDescription')}>
            <Loader2 aria-hidden="true" className="size-4 animate-spin text-muted-foreground" />
          </ManagedSettingRow>
        </div>
      </SectionCard>
    );
  }

  if (modelState.status === 'unavailable' || modelState.status === 'error') {
    return (
      <SectionCard title={t('mailSettings.overview.notificationsTitle')}>
        <div data-mail-settings-state={modelState.status}>
          <ManagedSettingRow
            title={t('mailSettings.overview.unavailableTitle')}
            description={modelState.message}>
            <Button
              size="sm"
              type="button"
              variant="outline"
              onClick={() => { void loadPrefs(); }}>
              {t('mailSettings.common.retry')}
            </Button>
          </ManagedSettingRow>
        </div>
      </SectionCard>
    );
  }

  const permissionCopy =
      notificationPermission === MailNotificationPermission.kDenied ?
      t('mailSettings.overview.permission.denied') :
      notificationPermission === MailNotificationPermission.kUnsupported ?
      t('mailSettings.overview.permission.unsupported') :
      notificationPermission === MailNotificationPermission.kGranted ?
      t('mailSettings.overview.permission.granted') :
      notificationPermission === MailNotificationPermission.kPromptPending ?
      t('mailSettings.overview.permission.pending') :
      t('mailSettings.overview.permission.notDetermined');

  return (
    <SectionCard
      title={t('mailSettings.overview.notificationsTitle')}
      description={t('mailSettings.overview.notificationsDescription')}>
      <div data-mail-settings-state={modelState.status}>
        {error ? (
          <p
            className="px-4 pt-4 text-xs leading-5 text-destructive sm:px-6"
            role={modelState.status === 'conflict' ? 'alert' : undefined}>
            {error}
          </p>
        ) : null}

        <ManagedSettingRow
          title={t('mailSettings.overview.desktopNotifications')}
          description={t('mailSettings.overview.desktopNotificationsDescription')}>
          <Toggle
            disabled={pendingKeysRef.current.has('desktop_notifications')}
            enabled={prefs.desktop_notifications}
            label={t('mailSettings.overview.desktopNotifications')}
            onToggle={next => updatePref('desktop_notifications', next)}
          />
        </ManagedSettingRow>

        <ManagedSettingRow
          title={t('mailSettings.overview.notificationPreview')}
          description={t('mailSettings.overview.notificationPreviewDescription')}>
          <SelectShell<NotificationPreview>
            ariaLabel={t('mailSettings.overview.notificationPreview')}
            options={NOTIFICATION_PREVIEW_OPTIONS.map(option => ({
              value: option.value,
              label: t(option.labelKey),
              description: t(option.descriptionKey),
            }))}
            value={prefs.notification_preview}
            onChange={value => updatePref('notification_preview', value)}
          />
        </ManagedSettingRow>

        <ManagedSettingRow
          title={t('mailSettings.overview.unreadBadge')}
          description={t('mailSettings.overview.unreadBadgeDescription')}>
          <Toggle
            disabled={pendingKeysRef.current.has('unread_badge_enabled')}
            enabled={prefs.unread_badge_enabled}
            label={t('mailSettings.overview.unreadBadge')}
            onToggle={next => updatePref('unread_badge_enabled', next)}
          />
        </ManagedSettingRow>

        <ManagedSettingRow
          title={t('mailSettings.overview.syncInterval')}
          description={t('mailSettings.overview.syncIntervalDescription')}>
          <SelectShell<string>
            ariaLabel={t('mailSettings.overview.syncInterval')}
            options={SYNC_INTERVAL_OPTIONS.map(
                option => ({label: t(option.labelKey), value: String(option.value)}))}
            value={String(prefs.sync_interval)}
            onChange={value => updatePref('sync_interval', Number(value))}
          />
        </ManagedSettingRow>

        <ManagedSettingRow
          title={t('mailSettings.overview.systemPermission')}
          description={<span role="status">{permissionCopy}</span>}>
          {notificationPermission === MailNotificationPermission.kNotDetermined ? (
            <Button
              size="sm"
              type="button"
              variant="outline"
              onClick={async () => {
                const {permission} =
                    await handler.mailRequestNotificationPermission();
                if (mountedRef.current) setNotificationPermission(permission);
              }}>
              {t('mailSettings.overview.allowNotifications')}
            </Button>
          ) : null}
        </ManagedSettingRow>
      </div>
    </SectionCard>
  );
}
