// Copyright 2026 Maho Browser. All rights reserved.

import {useCallback, useEffect, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';
import {Loader2} from 'lucide-react';
import {Button} from '../common/ui/button';
import {Switch} from '../common/ui/switch';
import {Select, SelectContent, SelectItem, SelectTrigger, SelectValue} from '../common/ui/select';
import {PaneShell, SectionCard} from './shell';
import {classifyMailSettingsFailure, type MailSettingsState} from './mail_settings_state';
import type {PaneDefinition} from './models';
import type {MahoSettingsStore} from './store';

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
  const [modelState, setModelState] = useState<MailSettingsState<CalendarPrefs>>({status: 'loading'});
  const [error, setError] = useState('');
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
        setModelState(classifyMailSettingsFailure(prefsError ?? {message: prefsJson}, t('mailSettings.calendar.loadFailed')));
        return;
      }
      const nextPrefs = normalizeCalendarPrefs(prefsJson);
      setPrefs(nextPrefs);

      const {ok: okCal, resultJson: calJson} = await handler.mailListAccountCalendars('');
      if (mountedRef.current) {
        if (okCal && calJson) {
          setCalendars(JSON.parse(calJson) as AccountCalendar[]);
        } else {
          setError(t('mailSettings.calendar.calendarsLoadFailed'));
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
        setError(t('mailSettings.calendar.updateFailed'));
      }
    } catch {
      if (mountedRef.current) {
        setPrefs(previous);
        setError(t('mailSettings.calendar.updateFailed'));
      }
    }
  };

  const toggleCalendarVisibility = async (id: string, currentVisible: boolean) => {
    const {ok} = await handler.mailSetCalendarVisibility(id, !currentVisible);
    if (ok) {
      void loadCalendarData();
    } else {
      setError(t('mailSettings.calendar.visibilityFailed'));
    }
  };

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
            {error && <p className="p-4 text-sm text-destructive">{error}</p>}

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
            </div>
          </SectionCard>

          <SectionCard title={t('mailSettings.calendar.calendars')}>
            <div className="divide-y divide-border">
              {calendars.map((cal) => (
                <div key={cal.id} className="flex items-center justify-between p-4">
                  <div>
                    <h4 className="font-semibold text-sm">{cal.name}</h4>
                  </div>
                  <Switch aria-label={cal.name} checked={cal.visible} onCheckedChange={() => toggleCalendarVisibility(cal.id, cal.visible)} />
                </div>
              ))}
              {calendars.length === 0 && (
                <p className="p-4 text-center text-sm text-muted-foreground">{t('mailSettings.calendar.empty')}</p>
              )}
            </div>
          </SectionCard>
        </div>
      )}
      </div>
    </PaneShell>
  );
}
