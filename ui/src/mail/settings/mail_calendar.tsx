// Copyright 2026 Maho Browser. All rights reserved.

import {useCallback, useEffect, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';
import {Loader2, RefreshCw} from 'lucide-react';
import {Button} from '../common/ui/button';
import {Input} from '../common/ui/input';
import {Switch} from '../common/ui/switch';
import {Select, SelectContent, SelectItem, SelectTrigger, SelectValue} from '../common/ui/select';
import {PaneShell, SectionCard} from './shell';
import {classifyMailSettingsFailure, type MailSettingsState} from './mail_settings_state';
import type {PaneDefinition} from './models';
import type {MahoSettingsStore} from './store';
import * as api from '../app/api';

interface CalendarAccountOption {
  id: string;
  email: string;
  provider?: string;
  auth_type?: string;
  caldav_url?: string | null;
  caldav_username?: string | null;
}

interface CalendarPrefs {
  hide_weekends: boolean;
  week_start: number; // 0=Sunday, 1=Monday
  working_hours_start: string;
  working_hours_end: string;
  default_reminder_minutes: number;
}

interface AccountCalendar {
  id: string;
  account_id: string;
  name: string;
  visible: boolean;
}

// Mirrors the rows seeded by the mail-core migration (calendar.*), which is
// also what the Mail calendar falls back to, so Settings and the calendar
// agree even before the first write.
export const DEFAULT_CALENDAR_PREFS: CalendarPrefs = {
  hide_weekends: false,
  week_start: 0,
  working_hours_start: '09:00',
  working_hours_end: '18:00',
  default_reminder_minutes: 10,
};

// The page handler always answers with a complete object, but a failed or
// stale backend can still put `null`, a bare string, or a partial dict on the
// wire. Normalizing at this boundary keeps pane state a real CalendarPrefs:
// reading `hide_weekends` off a null payload threw during render and tore down
// the whole settings app.
export function normalizeCalendarPrefs(prefsJson: string): CalendarPrefs {
  let parsed: unknown;
  try {
    parsed = JSON.parse(prefsJson);
  } catch {
    return DEFAULT_CALENDAR_PREFS;
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return DEFAULT_CALENDAR_PREFS;
  }
  const source = parsed as Record<string, unknown>;
  return {
    hide_weekends: typeof source.hide_weekends === 'boolean' ?
        source.hide_weekends :
        DEFAULT_CALENDAR_PREFS.hide_weekends,
    week_start: typeof source.week_start === 'number' ?
        source.week_start :
        DEFAULT_CALENDAR_PREFS.week_start,
    working_hours_start: typeof source.working_hours_start === 'string' ?
        source.working_hours_start :
        DEFAULT_CALENDAR_PREFS.working_hours_start,
    working_hours_end: typeof source.working_hours_end === 'string' ?
        source.working_hours_end :
        DEFAULT_CALENDAR_PREFS.working_hours_end,
    default_reminder_minutes:
        typeof source.default_reminder_minutes === 'number' ?
        source.default_reminder_minutes :
        DEFAULT_CALENDAR_PREFS.default_reminder_minutes,
  };
}

export function MailCalendarPane({pane, store}: {pane: PaneDefinition; store: MahoSettingsStore}) {
  const {t} = useTranslation();
  const handler = store.getHandler();
  const router = store.getCallbackRouter();
  const mountedRef = useRef(true);

  const [prefs, setPrefs] = useState<CalendarPrefs>(DEFAULT_CALENDAR_PREFS);
  const [calendars, setCalendars] = useState<AccountCalendar[]>([]);
  const [accounts, setAccounts] = useState<CalendarAccountOption[]>([]);
  const [caldavAccountId, setCaldavAccountId] = useState('');
  const [caldavUrl, setCaldavUrl] = useState('https://caldav.icloud.com/');
  const [caldavUsername, setCaldavUsername] = useState('');
  const [caldavPassword, setCaldavPassword] = useState('');
  const [caldavSaving, setCaldavSaving] = useState(false);
  const [syncingAll, setSyncingAll] = useState(false);
  const [statusMessage, setStatusMessage] = useState('');
  const [modelState, setModelState] = useState<MailSettingsState<CalendarPrefs>>({status: 'loading'});
  const [error, setError] = useState('');
  // The card whose action failed shows the error, so it appears next to what the user just changed.
  const [errorCard, setErrorCard] = useState<'prefs' | 'calendars' | 'caldav'>('prefs');
  const showError = (card: 'prefs' | 'calendars' | 'caldav', message: string) => {
    setErrorCard(card);
    setError(message);
  };
  useEffect(() => {
    // StrictMode mounts, unmounts and mounts again; a ref set false by the first cleanup must come back.
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const hasLoadedRef = useRef(false);

  const loadCalendarData = useCallback(async () => {
    // Only the first load replaces the pane with a spinner; later reloads
    // (after toggles or sync events) refresh in place.
    if (!hasLoadedRef.current) setModelState({status: 'loading'});
    setError('');
    try {
      const {ok: okPrefs, resultJson: prefsJson, error: prefsError} = await handler.mailGetCalendarPrefs();
      if (!mountedRef.current) return;
      if (!okPrefs) {
        setModelState(classifyMailSettingsFailure(prefsError, t('mailSettings.calendar.loadFailed'), t('mailSettings.common.serviceUnavailable')));
        return;
      }
      const nextPrefs = normalizeCalendarPrefs(prefsJson);
      setPrefs(nextPrefs);

      const {ok: okCal, resultJson: calJson} = await handler.mailListAccountCalendars('');
      if (mountedRef.current) {
        if (okCal && calJson) {
          setCalendars(JSON.parse(calJson) as AccountCalendar[]);
        } else {
          showError('calendars', t('mailSettings.calendar.calendarsLoadFailed'));
        }
        if (typeof handler.mailListAccounts === 'function') {
          try {
            const accRes = await handler.mailListAccounts();
            if (mountedRef.current && accRes?.ok && accRes.resultJson) {
              const parsed = JSON.parse(accRes.resultJson) as CalendarAccountOption[];
              if (Array.isArray(parsed)) {
                setAccounts(parsed);
                if (parsed.length > 0 && !caldavAccountId) {
                  setCaldavAccountId(parsed[0].id);
                  setCaldavUsername(parsed[0].caldav_username || parsed[0].email || '');
                  if (parsed[0].caldav_url) setCaldavUrl(parsed[0].caldav_url);
                }
              }
            }
          } catch {
            // Optional in partial test harnesses.
          }
        }
        setModelState({status: 'ready', data: nextPrefs});
        hasLoadedRef.current = true;
      }
    } catch {
      if (!mountedRef.current) return;
      setModelState({status: 'error', message: t('mailSettings.calendar.loadFailed')});
    }
  }, [handler, t]);

  useEffect(() => {
    void loadCalendarData();
  }, [loadCalendarData]);

  useEffect(() => {
    const listenerId = router.onMailCalendarChanged.addListener(() => {
      void loadCalendarData();
    });
    return () => {
      router.removeListener(listenerId);
    };
  }, [router, loadCalendarData]);

  const updatePrefs = async (newPrefs: CalendarPrefs) => {
    const previous = prefs;
    setPrefs(newPrefs);
    setError('');
    try {
      const {ok} = await handler.mailSetCalendarPrefs(JSON.stringify(newPrefs));
      if (!ok) {
        setPrefs(previous);
        showError('prefs', t('mailSettings.calendar.updateFailed'));
      }
    } catch {
      if (mountedRef.current) {
        setPrefs(previous);
        showError('prefs', t('mailSettings.calendar.updateFailed'));
      }
    }
  };

  const updateWorkingHours = (start: string, end: string) => {
    if (!start || !end) return;
    if (start >= end) {
      setPrefs({...prefs, working_hours_start: start, working_hours_end: end});
      showError('prefs', t('mailSettings.calendar.workingHoursInvalid'));
      return;
    }
    void updatePrefs({...prefs, working_hours_start: start, working_hours_end: end});
  };

  const toggleCalendarVisibility = async (id: string, currentVisible: boolean) => {
    const {ok} = await handler.mailSetCalendarVisibility(id, !currentVisible);
    if (ok) {
      void loadCalendarData();
    } else {
      showError('calendars', t('mailSettings.calendar.visibilityFailed'));
    }
  };

  const handleSaveCaldav = async () => {
    if (!caldavAccountId || !caldavUrl.trim()) return;
    setCaldavSaving(true);
    setError('');
    setStatusMessage('');
    try {
      await api.configureCaldav(
        caldavAccountId,
        caldavUrl.trim(),
        caldavUsername.trim(),
        caldavPassword || undefined,
      );
      await api.syncAccountCalendar(caldavAccountId);
      setCaldavPassword('');
      setStatusMessage(t('mailSettings.calendar.caldavSaved'));
      await loadCalendarData();
    } catch {
      showError('caldav', t('mailSettings.calendar.caldavFailed'));
    } finally {
      setCaldavSaving(false);
    }
  };

  const handleSyncAllCalendars = async () => {
    if (accounts.length === 0) return;
    setSyncingAll(true);
    setError('');
    setStatusMessage('');
    try {
      const results = await Promise.allSettled(accounts.map((acc) => api.syncAccountCalendar(acc.id)));
      const failure = results.find((result) => result.status === 'rejected');
      if (failure) throw failure.reason;
      setStatusMessage(t('mailSettings.calendar.syncSuccess'));
      await loadCalendarData();
    } catch {
      showError('calendars', t('mailSettings.calendar.syncFailed'));
    } finally {
      setSyncingAll(false);
    }
  };

  const outlookAccounts = accounts.filter(
    (a) => a.provider === 'outlook' || a.auth_type === 'oauth2_microsoft',
  );

  return (
    <PaneShell pane={pane}>
      <div data-mail-settings-state={modelState.status}>
      {modelState.status === 'loading' ? (
        <p className="py-4 text-center text-sm text-muted-foreground"><Loader2 className="mr-2 inline size-4 animate-spin" />{t('mailSettings.calendar.loading')}</p>
      ) : modelState.status === 'unavailable' || modelState.status === 'error' ? (
        <div className="flex flex-wrap items-center justify-between gap-3 p-4 text-sm text-muted-foreground"><span>{modelState.message}</span><Button type="button" size="sm" variant="outline" onClick={() => { void loadCalendarData(); }}>{t('mailSettings.common.retry')}</Button></div>
      ) : (
        <div className="space-y-6">
          <SectionCard title={t('mailSettings.calendar.preferences')}>
            {error && errorCard === 'prefs' && <p className="p-4 text-sm text-destructive" role="alert">{error}</p>}

            <div className="divide-y divide-border">
              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.calendar.hideWeekends')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.calendar.hideWeekendsDescription')}</p>
                </div>
                <Switch aria-label={t('mailSettings.calendar.hideWeekends')} checked={prefs.hide_weekends} onCheckedChange={(checked) => updatePrefs({...prefs, hide_weekends: checked})} />
              </div>

              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.calendar.weekStart')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.calendar.weekStartDescription')}</p>
                </div>
                <Select value={String(prefs.week_start)} onValueChange={(val) => updatePrefs({...prefs, week_start: Number(val)})}>
                  <SelectTrigger className="w-[180px]" aria-label={t('mailSettings.calendar.weekStart')}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="0">{t('mailSettings.calendar.sunday')}</SelectItem>
                    <SelectItem value="1">{t('mailSettings.calendar.monday')}</SelectItem>
                  </SelectContent>
                </Select>
              </div>

              <div className="flex items-center justify-between p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.calendar.defaultReminder')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.calendar.defaultReminderDescription')}</p>
                </div>
                <Select value={String(prefs.default_reminder_minutes)} onValueChange={(val) => updatePrefs({...prefs, default_reminder_minutes: Number(val)})}>
                  <SelectTrigger className="w-[180px]" aria-label={t('mailSettings.calendar.defaultReminder')}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="5">{t('mailSettings.calendar.minutesBefore', {count: 5})}</SelectItem>
                    <SelectItem value="10">{t('mailSettings.calendar.minutesBefore', {count: 10})}</SelectItem>
                    <SelectItem value="15">{t('mailSettings.calendar.minutesBefore', {count: 15})}</SelectItem>
                    <SelectItem value="30">{t('mailSettings.calendar.minutesBefore', {count: 30})}</SelectItem>
                    <SelectItem value="60">{t('mailSettings.calendar.hoursBefore', {count: 1})}</SelectItem>
                  </SelectContent>
                </Select>
              </div>

              <div className="flex flex-wrap items-center justify-between gap-3 p-4">
                <div>
                  <h4 className="font-semibold text-sm">{t('mailSettings.calendar.workingHours')}</h4>
                  <p className="text-xs text-muted-foreground">{t('mailSettings.calendar.workingHoursDescription')}</p>
                </div>
                <div className="flex items-center gap-2">
                  <Input
                    type="time"
                    className="w-[120px] pointer-coarse:h-11"
                    aria-label={t('mailSettings.calendar.workingHoursStart')}
                    value={prefs.working_hours_start}
                    onChange={(e) => updateWorkingHours(e.target.value, prefs.working_hours_end)}
                  />
                  <span className="text-sm text-muted-foreground" aria-hidden="true">–</span>
                  <Input
                    type="time"
                    className="w-[120px] pointer-coarse:h-11"
                    aria-label={t('mailSettings.calendar.workingHoursEnd')}
                    value={prefs.working_hours_end}
                    onChange={(e) => updateWorkingHours(prefs.working_hours_start, e.target.value)}
                  />
                </div>
              </div>
            </div>
          </SectionCard>

          <SectionCard
            title={t('mailSettings.calendar.calendars')}
            action={accounts.length > 0 ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={syncingAll}
                onClick={() => void handleSyncAllCalendars()}
              >
                <RefreshCw className={`mr-1.5 size-3.5 ${syncingAll ? 'animate-spin' : ''}`} aria-hidden="true" />
                {t('mailSettings.calendar.syncNow')}
              </Button>
            ) : undefined}
          >
            {statusMessage && <p className="px-4 pt-3 text-xs text-primary">{statusMessage}</p>}
            {error && errorCard === 'calendars' && <p className="px-4 pt-3 text-sm text-destructive" role="alert">{error}</p>}
            <div className="divide-y divide-border">
              {calendars.map((cal) => {
                // Two accounts often both have a calendar named "Calendar": the account tells them apart.
                const accountEmail = accounts.find((acc) => acc.id === cal.account_id)?.email;
                return (
                  <div key={cal.id} className="flex items-center justify-between gap-3 p-4">
                    <div className="min-w-0">
                      <h4 className="truncate font-semibold text-sm">{cal.name}</h4>
                      {accountEmail ? <p className="truncate text-xs text-muted-foreground">{accountEmail}</p> : null}
                    </div>
                    <Switch aria-label={accountEmail ? `${cal.name} (${accountEmail})` : cal.name} checked={cal.visible} onCheckedChange={() => toggleCalendarVisibility(cal.id, cal.visible)} />
                  </div>
                );
              })}
              {calendars.length === 0 && (
                <p className="p-4 text-center text-sm text-muted-foreground">{t('mailSettings.calendar.empty')}</p>
              )}
            </div>
          </SectionCard>

          {outlookAccounts.length > 0 && (
            <SectionCard title={t('mailSettings.calendar.connectMicrosoftCalendar')}>
              <div className="divide-y divide-border">
                {outlookAccounts.map((acc) => (
                  <div key={acc.id} className="flex items-center justify-between gap-3 p-4">
                    <span className="truncate text-sm font-medium">{acc.email}</span>
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => void api.startCalendarOAuth('outlook', acc.id).catch(() => showError('calendars', t('mailSettings.calendar.syncFailed')))}
                    >
                      {t('mailSettings.calendar.connectMicrosoftCalendar')}
                    </Button>
                  </div>
                ))}
              </div>
            </SectionCard>
          )}

          {accounts.length > 0 && (
            <SectionCard
              title={t('mailSettings.calendar.caldavTitle')}
              description={t('mailSettings.calendar.caldavDescription')}
            >
              <div className="space-y-4 p-4">
                {error && errorCard === 'caldav' && <p className="text-sm text-destructive" role="alert">{error}</p>}
                <div className="flex flex-wrap gap-1.5">
                  <Button type="button" size="sm" variant="outline" onClick={() => setCaldavUrl('https://caldav.icloud.com/')}>
                    {t('mailSettings.calendar.caldavPresetIcloud')}
                  </Button>
                  <Button type="button" size="sm" variant="outline" onClick={() => setCaldavUrl('https://caldav.fastmail.com/dav/')}>
                    {t('mailSettings.calendar.caldavPresetFastmail')}
                  </Button>
                  <Button type="button" size="sm" variant="outline" onClick={() => setCaldavUrl('')}>
                    {t('mailSettings.calendar.caldavPresetCustom')}
                  </Button>
                </div>

                <div className="grid gap-2">
                  <label className="text-xs font-medium" htmlFor="caldav-account">{t('mailSettings.calendar.caldavAccount')}</label>
                  <Select
                    value={caldavAccountId}
                    onValueChange={(id) => {
                      setCaldavAccountId(id);
                      const picked = accounts.find((a) => a.id === id);
                      if (picked) {
                        setCaldavUsername(picked.caldav_username || picked.email || '');
                        if (picked.caldav_url) setCaldavUrl(picked.caldav_url);
                      }
                    }}
                  >
                    <SelectTrigger id="caldav-account" aria-label={t('mailSettings.calendar.caldavAccount')}>
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {accounts.map((acc) => (
                        <SelectItem key={acc.id} value={acc.id}>{acc.email}</SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>

                <div className="grid gap-2">
                  <label className="text-xs font-medium" htmlFor="caldav-url">{t('mailSettings.calendar.caldavUrl')}</label>
                  <Input
                    id="caldav-url"
                    value={caldavUrl}
                    onChange={(e) => setCaldavUrl(e.target.value)}
                    placeholder="https://caldav.icloud.com/"
                  />
                </div>

                <div className="grid gap-3 sm:grid-cols-2">
                  <div className="grid gap-2">
                    <label className="text-xs font-medium" htmlFor="caldav-username">{t('mailSettings.calendar.caldavUsername')}</label>
                    <Input
                      id="caldav-username"
                      value={caldavUsername}
                      onChange={(e) => setCaldavUsername(e.target.value)}
                    />
                  </div>
                  <div className="grid gap-2">
                    <label className="text-xs font-medium" htmlFor="caldav-password">{t('mailSettings.calendar.caldavPassword')}</label>
                    <Input
                      id="caldav-password"
                      type="password"
                      value={caldavPassword}
                      onChange={(e) => setCaldavPassword(e.target.value)}
                    />
                  </div>
                </div>

                <div className="flex justify-end">
                  <Button
                    type="button"
                    disabled={caldavSaving || !caldavAccountId || !caldavUrl.trim()}
                    onClick={() => void handleSaveCaldav()}
                  >
                    {caldavSaving && <Loader2 className="mr-2 size-4 animate-spin" aria-hidden="true" />}
                    {t('mailSettings.calendar.caldavSave')}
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
