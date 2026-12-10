// Copyright 2026 Maho Browser. All rights reserved.

export type MailSettingsState<T> =
    {readonly status: 'loading'}|
    {readonly status: 'ready'; readonly data: T}|
    {readonly status: 'empty'; readonly data: T}|
    {readonly status: 'unavailable'; readonly message: string}|
    {readonly status: 'error'; readonly message: string}|
    {readonly status: 'conflict'; readonly data: T; readonly message: string};

export function createMailSettingsContentState<T extends readonly unknown[]>(
    data: T): MailSettingsState<T> {
  return data.length === 0 ? {status: 'empty', data} : {status: 'ready', data};
}

/** A failed settings call: the structured mail error (`callMail(...).error`), if any. */
export interface MailSettingsFailure {
  readonly code?: string;
  readonly message?: string;
}

/**
 * Classifies a failure by its structured code, never by its text: `MAIL_UNAVAILABLE` (the
 * daemon has no mail backend) is "unavailable"; everything else is a bounded request error.
 * `unavailable: true` marks a failure the caller itself knows is a missing service.
 */
export function classifyMailSettingsFailure(
    failure: (MailSettingsFailure & {readonly unavailable?: boolean})|null|undefined,
    fallbackMessage: string):
    Extract<MailSettingsState<never>, {status: 'unavailable'|'error'}> {
  const message = (failure?.message ?? '').trim();
  if (failure?.unavailable || failure?.code === 'MAIL_UNAVAILABLE') {
    return {status: 'unavailable', message: message || fallbackMessage};
  }
  return {status: 'error', message: message || fallbackMessage};
}
