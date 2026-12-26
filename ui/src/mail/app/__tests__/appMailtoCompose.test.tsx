import {act, render, screen} from '@testing-library/react';
import {describe, expect, it, vi} from 'vitest';
import {App} from '../app';
import {TestProviders, createMockAccount} from '../test/mocks';
import * as api from '../api';
import {openMailtoCompose, takePendingMailtoDraft} from '../../shellTransport';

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
  listPinnedEmails: vi.fn(async () => []),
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
  ComposeModal: (p: {isOpen: boolean; initialTo?: string; initialSubject?: string; initialAttachments?: unknown[]}) =>
    p.isOpen ? <div data-testid="mail-compose">{`${p.initialTo}|${p.initialSubject}|${p.initialAttachments?.length}`}</div> : null,
}));
vi.mock('../components/account/AddAccountModal', () => ({AddAccountModal: () => null}));
vi.mock('../components/common/OnboardingTour', () => ({OnboardingTour: () => null}));
vi.mock('../components/calendar/CreateEventDialog', () => ({CreateEventDialog: () => null}));

describe('mailto compose', () => {
  it('opens one draft for a link queued before the app mounted, without attachments', async () => {
    vi.mocked(api.listAccounts).mockResolvedValue([createMockAccount()]);
    openMailtoCompose('mailto:a@example.com?subject=Cold&attach=/etc/passwd');
    openMailtoCompose('mailto:b@example.com?subject=Later');

    await act(async () => {render(<App />, {wrapper: TestProviders});});

    expect(screen.getByTestId('mail-compose').textContent).toBe('a@example.com|Cold|0');
    // The second link waits for this draft to close instead of replacing it.
    expect(takePendingMailtoDraft()?.subject).toBe('Later');
  });
});
