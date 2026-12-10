// Copyright 2026 Maho Browser. All rights reserved.

import {useCallback, useEffect, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';
import {Loader2} from 'lucide-react';
import {Button} from '../common/ui/button';
import {Switch} from '../common/ui/switch';
import {Select, SelectContent, SelectItem, SelectTrigger, SelectValue} from '../common/ui/select';
import {PaneShell, SectionCard} from './shell';
import {DEFAULT_BEHAVIOR_PREFS, parseBehaviorSnapshot, SYNC_INTERVAL_OPTIONS, type BehaviorPrefs} from './mail_behavior_prefs';
import {classifyMailSettingsFailure, type MailSettingsState} from './mail_settings_state';
import {MailBehaviorUpdateStatus, MailNotificationPermission} from './models';
import type {PaneDefinition} from './models';
import type {MahoSettingsStore} from './store';
import {AgentSendDelaySetting} from './mail_agent_send_delay';
import {isMailLanguage, resolveMailLanguage, writeMailLanguageOverride} from '../app/i18n/language';

export function MailBehaviorPane({pane, store}: {pane: PaneDefinition; store: MahoSettingsStore}) {
  const {t, i18n} = useTranslation();
  const handler = store.getHandler();
  const router = store.getCallbackRouter();
  const mountedRef = useRef(true);
  const pendingKeysRef = useRef(new Set<keyof BehaviorPrefs>());
  const commitChainRef = useRef<Promise<void>>(Promise.resolve());
  const loadSequenceRef = useRef(0);
  const [prefs, setPrefs] = useState<BehaviorPrefs>(DEFAULT_BEHAVIOR_PREFS);
  const prefsRef = useRef(prefs);
  const [modelState, setModelState] = useState<MailSettingsState<BehaviorPrefs>>(
      {status: 'loading'});
  const [error, setError] = useState('');

  const [notificationPermission, setNotificationPermission] = useState(
      MailNotificationPermission.kUnsupported);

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
      if (ok && snapshot) {
        const parsed = parseBehaviorSnapshot(
            snapshot.valueJson, Number(snapshot.revision));
        if (!parsed) {
          setModelState({status: 'error', message: t('mailSettings.behavior.loadFailed')});
          return;
        }
        if (pendingKeysRef.current.size > 0 ||
            parsed.revision < prefsRef.current.revision) return;
        prefsRef.current = parsed;
        setPrefs(parsed);
        setNotificationPermission(snapshot.notificationPermission);
        setModelState({status: 'ready', data: parsed});
      } else {
        setModelState(classifyMailSettingsFailure(
            {unavailable: true, message: t('mailSettings.common.serviceUnavailable')}, t('mailSettings.behavior.loadFailed')));
      }
    } catch {
      if (!mountedRef.current || sequence !== loadSequenceRef.current) return;
      setModelState(classifyMailSettingsFailure(
          null, t('mailSettings.behavior.loadFailed')));
    }
  }, [handler, t]);

  useEffect(() => {
    void loadPrefs();
  }, [loadPrefs]);

  useEffect(() => {
    const listenerId = router.onMailBehaviorChanged.addListener(() => {
      void loadPrefs();
    });
    return () => {
      router.removeListener(listenerId);
    };
  }, [router, loadPrefs]);

  const updatePref = (
      key: keyof BehaviorPrefs, value: string | boolean | number|string[]) => {
    const previousValue = prefsRef.current[key];
    const optimistic = {...prefsRef.current, [key]: value} as BehaviorPrefs;
    prefsRef.current = optimistic;
    pendingKeysRef.current.add(key);
    setPrefs(optimistic);
    setModelState({status: 'ready', data: optimistic});
    setError('');

    commitChainRef.current = commitChainRef.current.then(async () => {
      try {
        const expectedRevision = prefsRef.current.revision;
        const {result} = await handler.mailSetBehaviorPref(
            BigInt(expectedRevision), key, JSON.stringify(value));
        const parsed = parseBehaviorSnapshot(
            result.snapshot.valueJson, Number(result.snapshot.revision));
        pendingKeysRef.current.delete(key);
        setNotificationPermission(result.snapshot.notificationPermission);
        if (result.status === MailBehaviorUpdateStatus.kConflict) {
          const message = t('mailSettings.behavior.conflict');
          setError(message);
          if (parsed) {
            prefsRef.current = parsed;
            setPrefs(parsed);
            setModelState({status: 'conflict', data: parsed, message});
          }
        } else if (result.status !== MailBehaviorUpdateStatus.kApplied || !parsed) {
          const rolledBack = prefsRef.current[key] === value ?
              {...prefsRef.current, [key]: previousValue} as BehaviorPrefs :
              prefsRef.current;
          prefsRef.current = rolledBack;
          setPrefs(rolledBack);
          setError(t('mailSettings.behavior.updateFailed'));
        } else {
          const reconciled = {...parsed};
          for (const pendingKey of pendingKeysRef.current) {
            Object.assign(reconciled, {[pendingKey]: prefsRef.current[pendingKey]});
          }
          prefsRef.current = reconciled;
          setPrefs(reconciled);
          setModelState({status: 'ready', data: reconciled});
          if (key === 'language') {
            // Apply the explicit choice (or the return to the app language) right away.
            writeMailLanguageOverride(isMailLanguage(reconciled.language) ? reconciled.language : null);
            void i18n.changeLanguage(resolveMailLanguage());
          }
        }
      } catch {
        pendingKeysRef.current.delete(key);
        if (mountedRef.current) {
          const rolledBack = prefsRef.current[key] === value ?
              {...prefsRef.current, [key]: previousValue} as BehaviorPrefs :
              prefsRef.current;
          prefsRef.current = rolledBack;
          setPrefs(rolledBack);
          setError(t('mailSettings.behavior.updateFailed'));
        }
      }
    });
  };

  const permissionCopy = notificationPermission === MailNotificationPermission.kDenied ?
      t('mailSettings.overview.permission.denied') :
      notificationPermission === MailNotificationPermission.kUnsupported ?
      t('mailSettings.overview.permission.unsupported') :
      notificationPermission === MailNotificationPermission.kGranted ?
      t('mailSettings.overview.permission.granted') :
      notificationPermission === MailNotificationPermission.kPromptPending ?
      t('mailSettings.overview.permission.pending') :
      t('mailSettings.overview.permission.notDetermined');

  return (
    <PaneShell pane={pane}>
      <div data-mail-settings-state={modelState.status}>
      {modelState.status === 'loading' ? (
        <p className="py-4 text-center text-sm text-muted-foreground"><Loader2 className="mr-2 inline size-4 animate-spin" />{t('mailSettings.behavior.loading')}</p>
      ) : modelState.status === 'unavailable' || modelState.status === 'error' ? (
        <div className="flex flex-wrap items-center justify-between gap-3 p-4 text-sm text-muted-foreground">
          <span>{modelState.message}</span>
          <Button type="button" size="sm" variant="outline" onClick={() => { void loadPrefs(); }}>{t('mailSettings.common.retry')}</Button>
        </div>
      ) : (
        <div className="space-y-6">
          <SectionCard title={t('mailSettings.behavior.compositionTitle')}>
            {error && <p className="p-4 text-sm text-destructive" role={modelState.status === 'conflict' ? 'alert' : undefined}>{error}</p>}

            <div className="divide-y divide-border">
              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.undoSendDelay')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.undoSendDelayDescription')}</p>
                </div>
                <Select disabled={pendingKeysRef.current.has('undo_send_delay')} value={String(prefs.undo_send_delay)} onValueChange={(val) => updatePref('undo_send_delay', Number(val))}>
                  <SelectTrigger className="w-[180px]" aria-label={t('mailSettings.behavior.undoSendDelay')}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="0">{t('mailSettings.behavior.immediately')}</SelectItem>
                    <SelectItem value="5">{t('mailSettings.behavior.seconds', {count: 5})}</SelectItem>
                    <SelectItem value="10">{t('mailSettings.behavior.seconds', {count: 10})}</SelectItem>
                    <SelectItem value="30">{t('mailSettings.behavior.seconds', {count: 30})}</SelectItem>
                  </SelectContent>
                </Select>
              </div>

              <AgentSendDelaySetting />

              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.autoSaveDrafts')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.autoSaveDraftsDescription')}</p>
                </div>
                <Switch aria-label={t('mailSettings.behavior.autoSaveDrafts')} disabled={pendingKeysRef.current.has('auto_save_drafts')} checked={prefs.auto_save_drafts} onCheckedChange={(checked) => updatePref('auto_save_drafts', checked)} />
              </div>

              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.fontFamily')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.fontFamilyDescription')}</p>
                </div>
                <Select disabled={pendingKeysRef.current.has('email_body_font_family')} value={prefs.email_body_font_family} onValueChange={(val) => updatePref('email_body_font_family', val)}>
                  <SelectTrigger className="w-[180px]" aria-label={t('mailSettings.behavior.fontFamily')}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="system-ui">{t('mailSettings.behavior.systemDefault')}</SelectItem>
                    <SelectItem value="Georgia">{t('mailSettings.behavior.georgia')}</SelectItem>
                    <SelectItem value="Courier New">{t('mailSettings.behavior.courier')}</SelectItem>
                  </SelectContent>
                </Select>
              </div>

              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.language')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.languageDescription')}</p>
                </div>
                <Select disabled={pendingKeysRef.current.has('language')} value={isMailLanguage(prefs.language) ? prefs.language : 'system'} onValueChange={(val) => updatePref('language', val)}>
                  <SelectTrigger className="w-[180px]" aria-label={t('mailSettings.behavior.language')}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="system">{t('mailSettings.behavior.languageSystem')}</SelectItem>
                    <SelectItem value="en">English</SelectItem>
                    <SelectItem value="ko">한국어</SelectItem>
                  </SelectContent>
                </Select>
              </div>
            </div>
          </SectionCard>

          <SectionCard title={t('mailSettings.behavior.privacyTitle')}>
            <div className="divide-y divide-border">
              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.blockImages')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.blockImagesDescription')}</p>
                </div>
                <Switch aria-label={t('mailSettings.behavior.blockImages')} disabled={pendingKeysRef.current.has('block_remote_images')} checked={prefs.block_remote_images} onCheckedChange={(checked) => updatePref('block_remote_images', checked)} />
              </div>

              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.blockTrackers')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.blockTrackersDescription')}</p>
                </div>
                <Switch aria-label={t('mailSettings.behavior.blockTrackers')} disabled={pendingKeysRef.current.has('block_trackers')} checked={prefs.block_trackers} onCheckedChange={(checked) => updatePref('block_trackers', checked)} />
              </div>
            </div>
          </SectionCard>

          <SectionCard title={t('mailSettings.behavior.syncTitle')}>
            <div className="divide-y divide-border">
              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.syncInterval')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.syncIntervalDescription')}</p>
                </div>
                <Select disabled={pendingKeysRef.current.has('sync_interval')} value={String(prefs.sync_interval)} onValueChange={(val) => updatePref('sync_interval', Number(val))}>
                  <SelectTrigger className="w-[180px]" aria-label={t('mailSettings.behavior.syncInterval')}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {SYNC_INTERVAL_OPTIONS.map(option => (
                      <SelectItem key={option.value} value={String(option.value)}>{t(option.labelKey)}</SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>

              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.desktopNotifications')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.desktopNotificationsDescription')}</p>
                </div>
                <Switch aria-label={t('mailSettings.behavior.desktopNotifications')} disabled={pendingKeysRef.current.has('desktop_notifications')} checked={prefs.desktop_notifications} onCheckedChange={(checked) => updatePref('desktop_notifications', checked)} />
              </div>

              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.notificationPreview')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.overview.notificationPreviewDescription')}</p>
                </div>
                <Select disabled={pendingKeysRef.current.has('notification_preview')} value={prefs.notification_preview} onValueChange={(value) => updatePref('notification_preview', value)}>
                  <SelectTrigger className="w-[180px]" aria-label={t('mailSettings.overview.notificationPreview')}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="sender_subject">{t('mailSettings.overview.preview.senderSubject')}</SelectItem>
                    <SelectItem value="sender_only">{t('mailSettings.overview.preview.senderOnly')}</SelectItem>
                    <SelectItem value="generic">{t('mailSettings.overview.preview.generic')}</SelectItem>
                  </SelectContent>
                </Select>
              </div>

              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.unreadBadge')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.unreadBadgeDescription')}</p>
                </div>
                <Switch aria-label={t('mailSettings.behavior.unreadBadge')} disabled={pendingKeysRef.current.has('unread_badge_enabled')} checked={prefs.unread_badge_enabled} onCheckedChange={(checked) => updatePref('unread_badge_enabled', checked)} />
              </div>

              <div className="flex items-center justify-between gap-4 p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.behavior.systemPermission')}</h4>
                  <p className="text-xs text-muted-foreground" role="status">{permissionCopy}</p>
                </div>
                {notificationPermission === MailNotificationPermission.kNotDetermined && (
                  <Button type="button" size="sm" variant="outline" onClick={async () => {
                    const {permission} = await handler.mailRequestNotificationPermission();
                    if (mountedRef.current) setNotificationPermission(permission);
                  }}>{t('mailSettings.overview.allowNotifications')}</Button>
                )}
              </div>
            </div>
          </SectionCard>
        </div>
      )}
      </div>
    </PaneShell>
  );
}
