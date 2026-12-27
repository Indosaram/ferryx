import {act, fireEvent, render, screen} from '@testing-library/react';
import {afterEach, describe, expect, it, vi} from 'vitest';
import {App} from '../app';
import {TestProviders, createMockAccount} from '../test/mocks';
import * as api from '../api';
import {MailSourceContext} from '../pane_scope';
import {clearStashedDraft, hasStashedDraft, returnDraft, stashDraft, takeStashedDraft} from '../source_drafts';

vi.mock('../i18n', () => ({}));
vi.mock('../mojo_client', () => ({
  handler: {listAccounts: async () => ({ok: true, resultJson: '[{"id":"acc-1","email":"user@example.com","auth_type":"password"}]'}), getBrowserUiPrefs: async () => ({prefsJson: '{}'})},
  callbackRouter: {onAccountsChanged: {addListener: vi.fn()}, onBrowserUiPrefsChanged: {addListener: vi.fn()}, onLifecycleChanged: {addListener: vi.fn()}, onCalendar: {addListener: vi.fn()}, removeListener: vi.fn()},
}));
vi.mock('../api', () => ({
  getAccountCapabilities: () => new Promise(() => {}),
  listAccounts: vi.fn(), listFolders: vi.fn(async () => []), syncFolders: vi.fn(async () => []), listEmails: vi.fn(async () => []),
  listSavedSearches: vi.fn(async () => []), getAppSetting: vi.fn(async () => null), md5Hash: vi.fn(async () => 'hash'),
  startAutoSync: vi.fn(async () => undefined), stopAutoSync: vi.fn(async () => undefined), startScheduler: vi.fn(async () => undefined), stopScheduler: vi.fn(async () => undefined),
  listCalendarEvents: vi.fn(async () => []), listAccountCalendars: vi.fn(async () => []), listCalendarCategories: vi.fn(async () => []),
  listPinnedEmails: vi.fn(async () => []), listScheduledSends: vi.fn(async () => []),
}));
vi.mock('../hooks/useAuthStatus', () => ({useAuthStatus: () => ({authErrors: [], clearAuthError: vi.fn()})}));
vi.mock('../hooks/useReauthRetryQueue', () => ({useReauthRetryQueue: () => ({enqueueRetry: vi.fn()})}));
vi.mock('../hooks/useAutoSync', () => ({useAutoSync: () => {}}));
vi.mock('../hooks/useTrayBadge', () => ({useTrayBadge: () => {}}));
vi.mock('../hooks/useAppLifecycle', () => ({useAppLifecycle: () => {}}));
vi.mock('../hooks/useNetworkStatus', () => ({useNetworkStatus: () => ({isOnline: true, pendingMutationCount: 0})}));
vi.mock('../hooks/useNotificationSound', () => ({useNotificationSound: () => ({playSound: vi.fn()})}));
vi.mock('../hooks/useNotifications', () => ({useNotifications: () => ({notify: vi.fn()})}));
vi.mock('../hooks/useSettings', () => ({useSettings: () => ({syncInterval: 0, sidebarWidth: 240, emailListWidth: 350})}));
vi.mock('../components/compose/ComposeModal', () => ({
  ComposeModal: (p: {isOpen: boolean; initialTo?: string; initialSubject?: string; initialRestored?: boolean; onClose: () => void}) =>
    p.isOpen ? <button data-testid="mail-compose" data-restored={p.initialRestored} onClick={p.onClose}>{`${p.initialTo}|${p.initialSubject}`}</button> : null,
}));
vi.mock('../components/account/AddAccountModal', () => ({AddAccountModal: () => null}));
vi.mock('../components/common/OnboardingTour', () => ({OnboardingTour: () => null}));
vi.mock('../components/calendar/CreateEventDialog', () => ({CreateEventDialog: () => null}));

async function mount(source: string) {
  vi.mocked(api.listAccounts).mockResolvedValue([createMockAccount()]);
  await act(async () => {
    render(<MailSourceContext.Provider value={source}><App /></MailSourceContext.Provider>, {wrapper: TestProviders});
  });
}

describe('drafts keyed by mail source', () => {
  afterEach(() => {
    clearStashedDraft('local');
    clearStashedDraft('paired:a');
  });

  it('reopens only the composition of the source on screen, and forgets it once closed', async () => {
    const accountId = createMockAccount().id;
    stashDraft('local', {accountId, to: 'local@example.com', subject: 'Local'});
    stashDraft('paired:a', {accountId, to: 'paired@example.com', subject: 'Paired'});

    await mount('local');

    expect(screen.getByTestId('mail-compose').textContent).toBe('local@example.com|Local');
    expect(screen.getByTestId('mail-compose').getAttribute('data-restored')).toBe('true');
    expect(hasStashedDraft('paired:a')).toBe(true);
    fireEvent.click(screen.getByTestId('mail-compose'));
    expect(hasStashedDraft('local')).toBe(false);
  });

  it('reopens a send that failed after its view was gone, without losing the open draft', async () => {
    const accountId = createMockAccount().id;
    stashDraft('local', {accountId, to: 'open@example.com', subject: 'Open'});
    await mount('local');

    await act(async () => {
      returnDraft('local', {accountId, to: 'failed@example.com', subject: 'Failed'});
    });
    expect(screen.getByTestId('mail-compose').textContent).toBe('open@example.com|Open');

    await act(async () => {
      fireEvent.click(screen.getByTestId('mail-compose'));
    });
    expect(screen.getByTestId('mail-compose').textContent).toBe('failed@example.com|Failed');
    expect(takeStashedDraft('local')).toBeNull();
  });

  it('drops a composition whose account was removed', async () => {
    stashDraft('local', {accountId: 'removed', to: 'a@example.com'});

    await mount('local');

    expect(screen.queryByTestId('mail-compose')).toBeNull();
    expect(hasStashedDraft('local')).toBe(false);
  });
});
