import {describe, expect, it} from 'vitest';

import {
  classifyMailSettingsFailure,
  createMailSettingsContentState,
  mailSettingsFailureKey,
} from './mail_settings_state';

describe('Mail settings state contract', () => {
  it('distinguishes ready content from an authoritative empty result', () => {
    expect(createMailSettingsContentState(['one'])).toEqual({
      status: 'ready',
      data: ['one'],
    });
    expect(createMailSettingsContentState([])).toEqual({
      status: 'empty',
      data: [],
    });
  });

  it('classifies service availability separately from bounded request errors', () => {
    expect(classifyMailSettingsFailure(
        {code: 'MAIL_UNAVAILABLE', message: 'mail helper exited'},
        'Could not load mail settings', 'Mail service unavailable')).toEqual({
      status: 'unavailable',
      message: 'Mail service unavailable',
    });
    expect(classifyMailSettingsFailure(
        {unavailable: true, message: 'Mail service unavailable'},
        'Could not load mail settings')).toEqual({
      status: 'unavailable',
      message: 'Mail service unavailable',
    });
    expect(classifyMailSettingsFailure(null, 'Could not load mail settings')).toEqual({
      status: 'error',
      message: 'Could not load mail settings',
    });
  });

  it('never classifies by message text and never shows the backend text', () => {
    expect(classifyMailSettingsFailure(
        {code: 'MAIL_FAILED', message: 'service unavailable upstream'},
        'Could not load mail settings')).toEqual({
      status: 'error',
      message: 'Could not load mail settings',
    });
  });

  it('picks a translated message by the structured code', () => {
    expect(mailSettingsFailureKey({code: 'MAIL_AUTH_REQUIRED', message: 'token expired'}, 'fallback.key'))
        .toBe('mailSettings.common.authRequired');
    expect(mailSettingsFailureKey({code: 'MAIL_FAILED', message: 'imap said no'}, 'fallback.key'))
        .toBe('fallback.key');
    expect(mailSettingsFailureKey(null, 'fallback.key')).toBe('fallback.key');
  });
});
