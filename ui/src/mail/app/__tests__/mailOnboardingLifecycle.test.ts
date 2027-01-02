import {afterEach, describe, expect, it, vi} from 'vitest';

import type {MailOnboardingApi} from '../../common/mail/mail_onboarding_api';
import {
  MailOnboardingLifecycle,
  type LifecycleDelegate,
} from '../../common/mail/mail_onboarding_lifecycle';

describe('MailOnboardingLifecycle readiness', () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it('stops claiming automatic retries after the retry budget is exhausted', async () => {
    vi.useFakeTimers();
    const listAccounts = vi.fn<MailOnboardingApi['listAccounts']>()
      .mockResolvedValue({ok: false, resultJson: 'mail helper unavailable'});
    const api: MailOnboardingApi = {
      listAccounts,
      addAccount: vi.fn(),
      testConnection: vi.fn(),
      discoverMailSettings: vi.fn(),
      probeServerCertificate: vi.fn(),
      deleteAccount: vi.fn(),
      beginOAuth: vi.fn(),
      subscribeAccountsChanged: vi.fn(() => () => {}),
      cancelOAuth: vi.fn(),
      onComplete: vi.fn(),
    };
    const onReadinessChanged = vi.fn<LifecycleDelegate['onReadinessChanged']>();
    const delegate: LifecycleDelegate = {
      onAccountsLoaded: vi.fn(),
      onAccountsChanged: vi.fn(),
      onOAuthComplete: vi.fn(),
      onOAuthFailed: vi.fn(),
      onReadinessChanged,
    };
    const lifecycle = new MailOnboardingLifecycle(api, delegate);

    lifecycle.start();
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(250 + 500 + 1000);

    expect(listAccounts).toHaveBeenCalledTimes(4);
    expect(onReadinessChanged).toHaveBeenLastCalledWith('unavailable');
    expect(vi.getTimerCount()).toBe(0);

    lifecycle.destroy();
  });

  it('returns the plain unavailable message instead of raw backend OAuth refusal prose', async () => {
    const beginOAuth = vi.fn<MailOnboardingApi['beginOAuth']>()
      .mockResolvedValue({ok: false, state: '', errorJson: 'missing client_id for provider gmail'});
    const api: MailOnboardingApi = {
      listAccounts: vi.fn().mockResolvedValue({ok: true, resultJson: '[]'}),
      addAccount: vi.fn(),
      testConnection: vi.fn(),
      discoverMailSettings: vi.fn(),
      probeServerCertificate: vi.fn(),
      deleteAccount: vi.fn(),
      beginOAuth,
      subscribeAccountsChanged: vi.fn(() => () => {}),
      cancelOAuth: vi.fn(),
      onComplete: vi.fn(),
    };
    const delegate: LifecycleDelegate = {
      onAccountsLoaded: vi.fn(),
      onAccountsChanged: vi.fn(),
      onOAuthComplete: vi.fn(),
      onOAuthFailed: vi.fn(),
      onReadinessChanged: vi.fn(),
    };
    const lifecycle = new MailOnboardingLifecycle(api, delegate);

    const result = await lifecycle.beginOAuth('gmail');

    expect(result).toEqual({ok: false, errorMessage: 'OAuth is unavailable. Try IMAP instead.'});

    lifecycle.destroy();
  });

  it('keeps the generic message for secret- or path-shaped backend errors', async () => {
    const beginOAuth = vi.fn<MailOnboardingApi['beginOAuth']>()
      .mockResolvedValueOnce({ok: false, state: '', errorJson: 'token=abc123 secret'})
      .mockResolvedValueOnce({ok: false, state: '', errorJson: 'loopback bind failed: /Users/indo/x'});
    const api: MailOnboardingApi = {
      listAccounts: vi.fn().mockResolvedValue({ok: true, resultJson: '[]'}),
      addAccount: vi.fn(),
      testConnection: vi.fn(),
      discoverMailSettings: vi.fn(),
      probeServerCertificate: vi.fn(),
      deleteAccount: vi.fn(),
      beginOAuth,
      subscribeAccountsChanged: vi.fn(() => () => {}),
      cancelOAuth: vi.fn(),
      onComplete: vi.fn(),
    };
    const delegate: LifecycleDelegate = {
      onAccountsLoaded: vi.fn(),
      onAccountsChanged: vi.fn(),
      onOAuthComplete: vi.fn(),
      onOAuthFailed: vi.fn(),
      onReadinessChanged: vi.fn(),
    };
    const lifecycle = new MailOnboardingLifecycle(api, delegate);

    await expect(lifecycle.beginOAuth('gmail'))
      .resolves.toEqual({ok: false, errorMessage: 'OAuth is unavailable. Try IMAP instead.'});
    await expect(lifecycle.beginOAuth('gmail'))
      .resolves.toEqual({ok: false, errorMessage: 'OAuth is unavailable. Try IMAP instead.'});

    lifecycle.destroy();
  });
});
