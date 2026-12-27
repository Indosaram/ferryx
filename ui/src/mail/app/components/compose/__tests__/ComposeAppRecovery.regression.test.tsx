import { act, fireEvent, render, screen } from '@testing-library/react';
import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';
import { App } from '../../../app';
import { TestProviders, createMockAccount, createMockEmail, createMockEmailDetail, createMockFolder } from '../../../test/mocks';
import * as api from '../../../api';
import type { ComposeEmailRequest, SendRequestedOptions } from '../../../types';

let lastModalProps: Record<string, any> = {};

// The Toast module exports no `toast`; the mocked `useToast` hands this one to every caller.
const { toast, settingsState } = vi.hoisted(() => ({
  toast: vi.fn<(kind: string, message: string) => void>(),
  settingsState: { undoSendDelay: 5 },
}));
// The real module stays (errorToastMessage builds the structured error toast, U14); only the
// toast sink is replaced.
vi.mock('../../ui/Toast', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../ui/Toast')>()),
  useToast: () => ({ toast }),
  Toaster: () => null,
}));

vi.mock('../../../i18n', () => ({}));
vi.mock('../../../mojo_client', () => ({
  handler: {
    listAccounts: async () => ({ ok: true, resultJson: '[{"id":"acc-1","email":"user@example.com","auth_type":"password"}]' }),
    getBrowserUiPrefs: async () => ({ prefsJson: '{}' }),
  },
  callbackRouter: {
    onAccountsChanged: { addListener: vi.fn() },
    onBrowserUiPrefsChanged: { addListener: vi.fn() },
    onLifecycleChanged: { addListener: vi.fn() },
    removeListener: vi.fn(),
  },
}));

vi.mock('../../../api', () => ({
  getAccountCapabilities: () => new Promise(() => {}),
  listAccounts: vi.fn(),
  listFolders: vi.fn(),
  syncFolders: vi.fn(),
  listEmails: vi.fn(),
  getEmail: vi.fn(),
  moveEmail: vi.fn(),
  deleteEmail: vi.fn(),
  reconnectAccount: vi.fn(),
  startOAuth2: vi.fn(),
  listSavedSearches: vi.fn(),
  searchEmails: vi.fn(),
  listPinnedEmails: vi.fn(),
  md5Hash: vi.fn(),
  getAppSetting: vi.fn(),
  startAutoSync: vi.fn(async () => undefined),
  stopAutoSync: vi.fn(async () => undefined),
  startScheduler: vi.fn(async () => undefined),
  stopScheduler: vi.fn(async () => undefined),
  listCalendarEvents: vi.fn(),
  listAccountCalendars: vi.fn(),
  listCalendarCategories: vi.fn(),
  toggleStar: vi.fn(),
  markRead: vi.fn(),
  getReplyContext: vi.fn(),
  sendEmail: vi.fn(),
  scheduleSend: vi.fn(),
  cancelScheduledSend: vi.fn(),
  listScheduledSends: vi.fn(),
  listAgentSendQueue: vi.fn(),
  permanentDeleteEmail: vi.fn(),
  saveDraft: vi.fn(),
  updateDraft: vi.fn(),
  getForwardedAttachments: vi.fn(),
  queueEmail: vi.fn(),
  syncFolder: vi.fn(),
}));

vi.mock('../../../hooks/useAuthStatus', () => ({ useAuthStatus: () => ({ authErrors: [], clearAuthError: vi.fn() }) }));
vi.mock('../../../hooks/useReauthRetryQueue', () => ({ useReauthRetryQueue: () => ({ enqueueRetry: vi.fn() }) }));
vi.mock('../../../hooks/useAutoSync', () => ({ useAutoSync: () => {} }));
vi.mock('../../../hooks/useTrayBadge', () => ({ useTrayBadge: () => {} }));
vi.mock('../../../hooks/useAppLifecycle', () => ({ useAppLifecycle: () => {} }));
vi.mock('../../../hooks/useDeepLink', () => ({ useDeepLink: () => {} }));
vi.mock('../../../hooks/useNetworkStatus', () => ({ useNetworkStatus: () => ({ isOnline: true, pendingMutationCount: 0 }) }));
vi.mock('../../../hooks/useNotificationSound', () => ({ useNotificationSound: () => ({ playSound: vi.fn() }) }));
vi.mock('../../../hooks/useNotifications', () => ({ useNotifications: () => ({ notify: vi.fn() }) }));
vi.mock('../../../hooks/useSettings', () => ({ useSettings: () => ({ syncInterval: 0, sidebarWidth: 240, emailListWidth: 350, undoSendDelay: settingsState.undoSendDelay }) }));
vi.mock('../../../components/account/AddAccountModal', () => ({ AddAccountModal: () => null }));
vi.mock('../../../components/common/OnboardingTour', () => ({ OnboardingTour: () => null }));
vi.mock('../../../components/calendar/CreateEventDialog', () => ({ CreateEventDialog: () => null }));
vi.mock('../../../components/layout/EmailContent', () => ({ EmailContent: () => null }));

vi.mock('../ComposeModal', () => ({
  ComposeModal: (props: any) => {
    lastModalProps = props;
    if (!props.isOpen) return null;
    return (
      <div data-testid="compose-modal">
        <span data-testid="modal-draft-id">{props.initialDraftId ?? ''}</span>
        <span data-testid="modal-subject">{props.initialSubject ?? ''}</span>
        <span data-testid="modal-body">{props.initialBody ?? ''}</span>
        <span data-testid="modal-body-html">{props.initialBodyHtml ?? ''}</span>
        <span data-testid="modal-account">{props.accountId ?? ''}</span>
        <button
          data-testid="simulate-send-btn"
          onClick={async () => {
            const req: ComposeEmailRequest = {
              account_id: props.accountId || 'acc-1',
              to: [props.initialTo || 'to@example.com'],
              subject: props.initialSubject || 'Subj',
              body_text: props.initialBody || 'Body',
              body_html: props.initialBodyHtml,
              attachments: props.initialAttachments,
            };
            const opts: SendRequestedOptions = {
              draftId: props.initialDraftId,
              composition: {
                accountId: props.accountId || 'acc-1',
                to: props.initialTo,
                subject: props.initialSubject,
                body: props.initialBody,
                bodyHtml: props.initialBodyHtml,
                attachments: props.initialAttachments,
                draftId: props.initialDraftId,
                readReceipt: props.initialReadReceipt,
              },
            };
            await props.onSendRequested?.(req, opts);
            props.onClose();
          }}
        >
          Send
        </button>
      </div>
    );
  },
}));

/**
 * Clicks Undo and waits for the cancel the app sent: Undo is async now (it cancels the
 * backend ScheduleSend row before restoring the composition), so the click alone settles nothing.
 */
async function clickUndo(button: HTMLElement = screen.getByRole('button', { name: 'Undo' })) {
  fireEvent.click(button);
  await vi.mocked(api.cancelScheduledSend).mock.results.at(-1)?.value;
}

describe("App compose recovery & draft integration", () => {
  const folders = [createMockFolder({ folder_type: "Inbox" }), createMockFolder({ folder_type: "Drafts", id: "drafts-1" })];

  beforeEach(() => {
    vi.resetAllMocks();
    lastModalProps = {};
    vi.useFakeTimers();
    Object.defineProperty(HTMLElement.prototype, 'offsetHeight', { configurable: true, get: () => 600 });
    vi.mocked(api.listAccounts).mockResolvedValue([createMockAccount({ id: "acc-1", email: "user@example.com" })]);
    vi.mocked(api.listFolders).mockResolvedValue(folders);
    vi.mocked(api.syncFolders).mockResolvedValue(folders.map(f => ({ ...f, unread_count: 0 })));
    vi.mocked(api.listEmails).mockResolvedValue([]);
    vi.mocked(api.syncFolder).mockResolvedValue([]);
    vi.mocked(api.listSavedSearches).mockResolvedValue([]);
    vi.mocked(api.getAppSetting).mockResolvedValue(null);
    vi.mocked(api.md5Hash).mockResolvedValue('hash');
    vi.mocked(api.listPinnedEmails).mockResolvedValue([]);
    vi.mocked(api.searchEmails).mockResolvedValue({ emails: [], total_count: 0, query: "" });
    vi.mocked(api.sendEmail).mockResolvedValue({ status: 'sent' });
    settingsState.undoSendDelay = 5;
    // Undo send is a backend ScheduleSend row (contract C5); each call answers a new row id.
    let nextRow = 0;
    vi.mocked(api.scheduleSend).mockImplementation(async () => ({ id: `row-${++nextRow}` }) as never);
    vi.mocked(api.cancelScheduledSend).mockResolvedValue({ changed: true, cancelled: true, status: 'cancelled' } as never);
    vi.mocked(api.listScheduledSends).mockResolvedValue([]);
    vi.mocked(api.listAgentSendQueue).mockResolvedValue([]);
    vi.mocked(api.saveDraft).mockResolvedValue('saved-pending');
    vi.mocked(api.updateDraft).mockResolvedValue(undefined);
    vi.mocked(api.deleteEmail).mockResolvedValue(undefined);
    vi.mocked(api.getForwardedAttachments).mockResolvedValue([
      { filename: "hydrated.pdf", mime_type: "application/pdf", data: "PDFBYTES" },
    ]);
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it('refuses to open a draft whose attachment bytes cannot be loaded', async () => {
    const email = createMockEmail({ id: 'broken', subject: 'Broken draft', is_draft: true });
    vi.mocked(api.listEmails).mockResolvedValue([email]);
    vi.mocked(api.getEmail).mockResolvedValue(createMockEmailDetail({ email, attachments: [{ id: 'a', email_id: email.id, filename: 'real.pdf', mime_type: 'application/pdf', size: 100, part_id: '1', content_id: null }] }));
    vi.mocked(api.getForwardedAttachments).mockRejectedValue(new Error('hydration failed'));
    await act(async () => { render(<App />, { wrapper: TestProviders }); });
    await act(async () => { fireEvent.click(screen.getByText('Broken draft')); });
    expect(lastModalProps.isOpen).toBe(false);
    // U14: a localized summary up front, the backend's own message behind "details".
    expect(toast).toHaveBeenCalledWith('error', { summary: expect.any(String), detail: 'hydration failed' });
    expect(api.saveDraft).not.toHaveBeenCalled();
    expect(api.sendEmail).not.toHaveBeenCalled();
  });

  it('retains security requirements when undo restores plaintext', async () => {
    await act(async () => { render(<App />, { wrapper: TestProviders }); });
    await act(async () => {
      await lastModalProps.onSendRequested({ account_id: 'acc-1', to: ['a@example.com'], subject: 'A', body_text: 'ciphertext' },
        { composition: { accountId: 'acc-1', body: 'secret', pgpEncrypt: true, smimeSign: false, smimeEncrypt: false } });
    });
    await act(async () => { await clickUndo(); });
    expect(lastModalProps.initialBody).toBe('secret');
    expect(lastModalProps.initialPgpEncrypt).toBe(true);
  });

  it('hands the delayed send to the backend scheduler at now + the undo delay', async () => {
    await act(async () => { render(<App />, { wrapper: TestProviders }); });
    const queuedAt = Date.now();
    await act(async () => {
      await lastModalProps.onSendRequested({ account_id: 'acc-1', to: ['a@example.com'], subject: 'A', body_text: 'ciphertext' },
        { composition: { accountId: 'acc-1', to: 'a@example.com', subject: 'A', body: 'secret', bodyHtml: '<b>secret</b>' } });
    });
    expect(api.scheduleSend).toHaveBeenCalledTimes(1);
    const scheduled = vi.mocked(api.scheduleSend).mock.calls[0][0];
    expect(scheduled).toEqual(expect.objectContaining({ account_id: 'acc-1', to: ['a@example.com'], body_text: 'ciphertext' }));
    // Timers are faked, so the clock has not moved: the row is due exactly undoSendDelay later.
    expect(Date.parse(scheduled.scheduled_at)).toBe(queuedAt + 5000);
    // The scheduled row is the only copy: no plaintext draft (F4) and no direct send.
    expect(api.saveDraft).not.toHaveBeenCalled();
    expect(api.sendEmail).not.toHaveBeenCalled();
    // The undo window ending leaves delivery to the daemon.
    await act(async () => { await vi.advanceTimersByTimeAsync(6000); });
    expect(api.sendEmail).not.toHaveBeenCalled();
    expect(api.cancelScheduledSend).not.toHaveBeenCalled();
    expect(screen.queryByRole('button', { name: 'Undo' })).not.toBeInTheDocument();
  });

  it('defers undo recovery until the active composition closes', async () => {
    await act(async () => { render(<App />, { wrapper: TestProviders }); });
    await act(async () => {
      await lastModalProps.onSendRequested({ account_id: 'acc-1', to: ['a@example.com'], subject: 'A', body_text: 'A body' },
        { composition: { accountId: 'acc-1', to: 'a@example.com', subject: 'A', body: 'A body' } });
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Compose' })); });
    const activeProps = lastModalProps;
    await act(async () => { await clickUndo(); });
    expect(api.cancelScheduledSend).toHaveBeenCalledWith('row-1');
    expect(lastModalProps.initialBody).toBe(activeProps.initialBody);
    expect(lastModalProps.initialTo).toBe(activeProps.initialTo);
    await act(async () => { lastModalProps.onClose(); });
    expect(lastModalProps.initialBody).toBe('A body');
    expect(lastModalProps.initialTo).toBe('a@example.com');
  });

  it('forwards an unselected row using its own attachment source and account', async () => {
    const email = createMockEmail({ id: 'forward-row', subject: 'Forward this row', account_id: 'acc-source', uid: 42, folder_id: 'source-folder', has_attachments: true });
    vi.mocked(api.listEmails).mockResolvedValue([email]);
    vi.mocked(api.getEmail).mockResolvedValue(createMockEmailDetail({ email }));
    vi.mocked(api.getReplyContext).mockResolvedValue({ original_subject: email.subject, original_from: 'sender@example.com', original_date: email.date, original_body_text: 'body', original_body_html: null });
    await act(async () => { render(<App />, { wrapper: TestProviders }); });
    await act(async () => { fireEvent.contextMenu(screen.getByText('Forward this row')); });
    await act(async () => { fireEvent.click(screen.getByText('Forward')); });
    expect(lastModalProps.forwardEmailUid).toBe(42);
    expect(lastModalProps.forwardFolderId).toBe('source-folder');
    expect(lastModalProps.accountId).toBe('acc-source');
  });

  it("C02 multiple delayed sends do not overwrite each other", async () => {
    await act(async () => {
      render(<App />, { wrapper: TestProviders });
    });

    // Open compose for message 1
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    });

    // Simulate send of message 1
    await act(async () => {
      await lastModalProps.onSendRequested(
        { account_id: "acc-1", to: ["m1@example.com"], subject: "Msg 1", body_text: "Text 1" },
        { draftId: "draft-1", composition: { accountId: "acc-1", to: "m1@example.com", subject: "Msg 1", body: "Text 1", draftId: "draft-1" } }
      );
      lastModalProps.onClose();
    });

    // Message 1 Undo button should be visible
    expect(screen.getAllByRole("button", { name: "Undo" })).toHaveLength(1);

    // Open compose for message 2
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    });

    // Simulate send of message 2
    await act(async () => {
      await lastModalProps.onSendRequested(
        { account_id: "acc-1", to: ["m2@example.com"], subject: "Msg 2", body_text: "Text 2" },
        { draftId: "draft-2", composition: { accountId: "acc-1", to: "m2@example.com", subject: "Msg 2", body: "Text 2", draftId: "draft-2" } }
      );
      lastModalProps.onClose();
    });

    // Both messages must have active Undo affordance (message 1 was NOT overwritten)
    expect(screen.getAllByRole("button", { name: "Undo" })).toHaveLength(2);
  });

  it("C02 Undo cancels the scheduled row and restores the composition without its discarded draft", async () => {
    await act(async () => {
      render(<App />, { wrapper: TestProviders });
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    });

    await act(async () => {
      await lastModalProps.onSendRequested(
        { account_id: "acc-1", to: ["client@example.com"], subject: "Confidential", body_text: "Body text" },
        { draftId: "draft-xyz", composition: { accountId: "acc-1", to: "client@example.com", subject: "Confidential", body: "Body text", draftId: "draft-xyz" } }
      );
      lastModalProps.onClose();
    });

    // The scheduled row replaced the autosaved draft, so the draft is gone already.
    expect(api.deleteEmail).toHaveBeenCalledWith("draft-xyz");

    // Click Undo
    const undoBtn = screen.getByRole("button", { name: "Undo" });
    await act(async () => {
      await clickUndo(undoBtn);
    });

    // Undo cancels the backend row; nothing is sent.
    expect(api.cancelScheduledSend).toHaveBeenCalledWith("row-1");
    expect(api.sendEmail).not.toHaveBeenCalled();

    // ComposeModal is restored with subject and body; the next autosave writes a fresh draft.
    expect(lastModalProps.isOpen).toBe(true);
    expect(lastModalProps.initialDraftId).toBeUndefined();
    expect(lastModalProps.initialSubject).toBe("Confidential");
    expect(lastModalProps.initialBody).toBe("Body text");
  });

  it("C02 Undo after the scheduler picked the row up says it is too late and restores nothing", async () => {
    vi.mocked(api.cancelScheduledSend).mockResolvedValueOnce({ changed: false, cancelled: false, status: "sending" } as never);
    await act(async () => {
      render(<App />, { wrapper: TestProviders });
    });
    await act(async () => {
      await lastModalProps.onSendRequested(
        { account_id: "acc-1", to: ["late@example.com"], subject: "Late", body_text: "Late body" },
        { composition: { accountId: "acc-1", to: "late@example.com", subject: "Late", body: "Late body" } },
      );
    });
    toast.mockClear();
    await act(async () => {
      await clickUndo();
    });
    expect(api.cancelScheduledSend).toHaveBeenCalledWith("row-1");
    expect(toast.mock.calls.map(([kind]) => kind)).toEqual(["warning"]);
    expect(lastModalProps.isOpen).toBe(false);
  });

  it("C02 a refused ScheduleSend keeps the draft and offers no undo", async () => {
    vi.mocked(api.scheduleSend).mockRejectedValueOnce(new Error("scheduler unavailable"));

    await act(async () => {
      render(<App />, { wrapper: TestProviders });
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    });

    // The rejection reaches the compose form, which keeps the composition open and shows it.
    let refusal: unknown;
    await act(async () => {
      try {
        await lastModalProps.onSendRequested(
          { account_id: "acc-1", to: ["dest@example.com"], subject: "Failed Send", body_text: "Lost text" },
          { draftId: "draft-fail", composition: { accountId: "acc-1", to: "dest@example.com", subject: "Failed Send", body: "Lost text", draftId: "draft-fail" } }
        );
      } catch (error) {
        refusal = error;
      }
    });
    expect(refusal).toEqual(new Error("scheduler unavailable"));

    expect(screen.queryByRole("button", { name: "Undo" })).not.toBeInTheDocument();
    // Must NOT delete the draft when nothing was scheduled
    expect(api.deleteEmail).not.toHaveBeenCalled();
    // Must NOT fall back to a direct send or a silent mobile duplicate queue
    expect(api.sendEmail).not.toHaveBeenCalled();
    expect(api.queueEmail).not.toHaveBeenCalled();
  });

  it("C02 discards the draft once the backend holds the scheduled row and never sends directly", async () => {
    await act(async () => {
      render(<App />, { wrapper: TestProviders });
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    });

    await act(async () => {
      await lastModalProps.onSendRequested(
        { account_id: "acc-1", to: ["dest@example.com"], subject: "Success", body_text: "Sent" },
        { draftId: "draft-del", composition: { accountId: "acc-1", to: "dest@example.com", subject: "Success", body: "Sent", draftId: "draft-del" } }
      );
      lastModalProps.onClose();
    });

    // The scheduled row is the source of truth: the draft goes right away, not after delivery,
    // so it cannot be sent a second time from Drafts.
    expect(api.scheduleSend).toHaveBeenCalledTimes(1);
    expect(api.deleteEmail).toHaveBeenCalledWith("draft-del");

    // Advance timer past delay: the daemon delivers, the UI does not.
    await act(async () => {
      vi.advanceTimersByTime(6000);
    });
    expect(api.sendEmail).not.toHaveBeenCalled();
    expect(api.deleteEmail).toHaveBeenCalledTimes(1);
  });

  it.each([
    ['sent', 'success'], ['queued', 'info'], ['uncertain', 'warning'],
  ] as const)('reports shell %s receipt without a second queue when undo send is off', async (status, severity) => {
    // With no undo delay the shell sends directly; the receipt decides the toast.
    settingsState.undoSendDelay = 0;
    vi.mocked(api.sendEmail).mockResolvedValueOnce({ status });
    await act(async () => { render(<App />, { wrapper: TestProviders }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Compose' })); });
    // The direct send is awaited by onSendRequested, so its receipt toast lands inside this act.
    toast.mockClear();
    await act(async () => {
      await lastModalProps.onSendRequested(
        { account_id: 'acc-1', to: ['dest@example.com'], subject: 'Receipt', body_text: 'Body' },
        { draftId: 'receipt-draft', composition: { accountId: 'acc-1', to: 'dest@example.com', subject: 'Receipt', body: 'Body', draftId: 'receipt-draft' } },
      );
      lastModalProps.onClose();
    });
    await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
    expect(api.sendEmail).toHaveBeenCalledOnce();
    expect(api.scheduleSend).not.toHaveBeenCalled();
    expect(api.queueEmail).not.toHaveBeenCalled();
    expect(api.deleteEmail).toHaveBeenCalledWith('receipt-draft');
    expect(toast.mock.calls.map(([kind]) => kind)).toEqual([severity]);
    expect(screen.queryByRole('button', { name: 'Undo' })).not.toBeInTheDocument();
  });

  it("C03 openDraftForEditing restores complete draft with html and attachments", async () => {
    const draftFields = {
      id: "draft-detail-1",
      folder_id: "folder-1",
      account_id: "acc-special",
      subject: "Complete Draft",
      has_attachments: true,
      mdn_requested: "receipt",
      is_draft: true,
      to_addresses: "recipient@example.com",
    };
    const draftEmail = createMockEmail(draftFields);
    const draftBody = { ...draftFields, body_text: "Plain text", body_html: "<b>Rich HTML</b>" };

    vi.mocked(api.listEmails).mockResolvedValue([draftEmail]);
    vi.mocked(api.syncFolder).mockResolvedValue([draftEmail]);
    vi.mocked(api.getEmail).mockResolvedValue(
      createMockEmailDetail({
        email: draftBody,
        attachments: [{ id: "a1", filename: "hydrated.pdf", mime_type: "application/pdf", size: 100, part_id: "1", email_id: "draft-detail-1", content_id: null }],
      })
    );

    await act(async () => {
      render(<App />, { wrapper: TestProviders });
    });

    // Click on draft in email list
    const draftItem = screen.getByText("Complete Draft");
    await act(async () => {
      fireEvent.click(draftItem);
    });

    expect(lastModalProps.isOpen).toBe(true);
    expect(lastModalProps.initialDraftId).toBe("draft-detail-1");
    expect(lastModalProps.initialBodyHtml).toBe("<b>Rich HTML</b>");
    expect(lastModalProps.initialAttachments).toEqual([
      { filename: "hydrated.pdf", mime_type: "application/pdf", data: "PDFBYTES" },
    ]);
    expect(lastModalProps.accountId).toBe("acc-special");
    expect(lastModalProps.initialReadReceipt).toBe(true);
  });
});
