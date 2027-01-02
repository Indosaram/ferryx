// The undo window for mail an agent sends (A2, contract C3). Backend setting
// `agent.mail_send_delay_seconds`: one of 10/20/30/60 s, default 30; a missing or unknown value
// reads as the default, so there is no "send immediately" choice for agents.

import {useCallback, useEffect, useState} from 'react';
import {useTranslation} from 'react-i18next';
import {Select, SelectContent, SelectItem, SelectTrigger, SelectValue} from '../common/ui/select';
import {ErrorNote} from '../../components/ui/ErrorNote';
import type {PlainError} from '../../lib/userFacingError';
import {mailPlainError} from '../app/mail_errors';
import {callMail} from '../app/mojo_client';

export const AGENT_SEND_DELAY_KEY = 'agent.mail_send_delay_seconds';
export const AGENT_SEND_DELAY_OPTIONS = [10, 20, 30, 60] as const;
export const AGENT_SEND_DELAY_DEFAULT = 30;

/** The stored value as one of the allowed delays (the backend applies the same rule). */
export function parseAgentSendDelay(stored: string | null | undefined): number {
  const value = Number.parseInt(stored ?? '', 10);
  return (AGENT_SEND_DELAY_OPTIONS as readonly number[]).includes(value) ? value : AGENT_SEND_DELAY_DEFAULT;
}

function decodeSetting(resultJson: string): string | null {
  try {
    const value = JSON.parse(resultJson) as unknown;
    return typeof value === 'string' ? value : null;
  } catch {
    return null;
  }
}

export function AgentSendDelaySetting() {
  const {t} = useTranslation();
  const [delay, setDelay] = useState<number>(AGENT_SEND_DELAY_DEFAULT);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  useEffect(() => {
    let cancelled = false;
    void (async () => {
      try {
        const read = await callMail('GetAppSetting', [AGENT_SEND_DELAY_KEY]);
        if (!cancelled && read.ok) setDelay(parseAgentSendDelay(decodeSetting(read.resultJson)));
      } catch {
        // Unavailable backend: the default is shown and is what the backend applies.
      }
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  const update = useCallback(async (next: number) => {
    const previous = delay;
    setDelay(next);
    setSaving(true);
    setError(null);
    try {
      const written = await callMail('SetAppSetting', [AGENT_SEND_DELAY_KEY, String(next)]);
      if (!written.ok) {
        setDelay(previous);
        setError(mailPlainError(written.error, t('mailSettings.behavior.agentSendDelaySaveFailed')));
      }
    } catch (failure) {
      setDelay(previous);
      setError(mailPlainError(failure, t('mailSettings.behavior.agentSendDelaySaveFailed')));
    } finally {
      setSaving(false);
    }
  }, [delay, t]);

  return (
    <div className="flex items-center justify-between gap-4 p-4" data-agent-send-delay>
      <div>
        <h4 className="font-semibold text-sm">{t('mailSettings.behavior.agentSendDelay')}</h4>
        <p className="text-xs text-muted-foreground">{t('mailSettings.behavior.agentSendDelayDescription')}</p>
        <ErrorNote error={error} className="mt-1" />
      </div>
      <Select disabled={saving} value={String(delay)} onValueChange={(val) => void update(Number(val))}>
        <SelectTrigger className="w-[180px]" aria-label={t('mailSettings.behavior.agentSendDelay')}>
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          {AGENT_SEND_DELAY_OPTIONS.map((seconds) => (
            <SelectItem key={seconds} value={String(seconds)}>{t('mailSettings.behavior.seconds', {count: seconds})}</SelectItem>
          ))}
        </SelectContent>
      </Select>
    </div>
  );
}
