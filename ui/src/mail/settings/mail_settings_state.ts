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
 * `unavailable: true` marks a failure the caller itself knows is a missing service; only its
 * caller-written message is shown. The backend's own text is a diagnostic and never reaches the
 * user: an error shows `fallbackMessage`, a missing service `unavailableMessage`.
 */
export function classifyMailSettingsFailure(
    failure: (MailSettingsFailure & {readonly unavailable?: boolean})|null|undefined,
    fallbackMessage: string,
    unavailableMessage: string = fallbackMessage):
    Extract<MailSettingsState<never>, {status: 'unavailable'|'error'}> {
  if (failure?.unavailable) {
    return {status: 'unavailable', message: (failure.message ?? '').trim() || unavailableMessage};
  }
  if (failure?.code === 'MAIL_UNAVAILABLE') {
    return {status: 'unavailable', message: unavailableMessage};
  }
  return {status: 'error', message: fallbackMessage};
}

/** Translation keys for the structured failures a user can act on; anything else uses the caller's fallback. */
const FAILURE_MESSAGE_KEYS: Readonly<Record<string, string>> = {
  MAIL_UNAVAILABLE: 'mailSettings.common.serviceUnavailable',
  MAIL_AUTH_REQUIRED: 'mailSettings.common.authRequired',
  MAIL_RATE_LIMITED: 'mailSettings.common.rateLimited',
  MAIL_OWNER_ONLY: 'mailSettings.common.ownerOnly',
};

/** The translation key to show for a failed settings call: by its structured code, else `fallbackKey`. */
export function mailSettingsFailureKey(
    failure: MailSettingsFailure|null|undefined, fallbackKey: string): string {
  return (failure?.code && FAILURE_MESSAGE_KEYS[failure.code]) || fallbackKey;
}
