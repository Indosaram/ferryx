import { renderHook, waitFor, act } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { useMailClient } from "../useMailClient";

vi.mock("../../api", () => ({
  listAccounts: vi.fn(),
  listFolders: vi.fn(),
  syncFolders: vi.fn(),
  listEmails: vi.fn(),
  syncFolder: vi.fn(),
  getEmail: vi.fn(),
  markRead: vi.fn(),
  toggleStar: vi.fn(),
  deleteEmail: vi.fn(),
}));

import * as api from "../../api";

// The Maho UI's plaintext snapshot of the last 50 inbox emails (F12).
const LEGACY_SNAPSHOT_KEY = "maho-mail-list-snapshot-v1";

const account = { id: "acc-1", email: "alice@example.com", display_name: "Alice", auth_type: "oauth2" };
const inbox = {
  id: "inbox-1", account_id: "acc-1", name: "Inbox", path: "INBOX",
  folder_type: "Inbox" as const, unread_count: 1, total_count: 2,
};
function email(id: string, subject: string) {
  return {
    id, account_id: "acc-1", folder_id: "inbox-1", uid: 1, message_id: `<${id}>`,
    subject, from_address: "bob@example.com", from_name: "Bob",
    date: "2026-09-29T10:00:00Z", snippet: "", is_read: false,
    is_starred: false, is_draft: false, has_attachments: false,
  };
}

describe("useMailClient keeps no mail content in localStorage", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  it("never persists the loaded inbox", async () => {
    vi.mocked(api.listAccounts).mockResolvedValue([account]);
    vi.mocked(api.listFolders).mockResolvedValue([inbox]);
    vi.mocked(api.listEmails).mockResolvedValue([email("e1", "Hello")]);

    const { result } = renderHook(() => useMailClient());
    await waitFor(() => expect(result.current.accounts).toHaveLength(1));
    await act(async () => {
      await result.current.loadAllFolders();
    });
    await waitFor(() => expect(result.current.emails).toHaveLength(1));

    const stored = Object.keys(localStorage).map((key) => localStorage.getItem(key) ?? "");
    expect(stored.some((value) => value.includes("Hello"))).toBe(false);
  });

  it("deletes a snapshot an older build left behind and does not paint it", () => {
    localStorage.setItem(LEGACY_SNAPSHOT_KEY, JSON.stringify({
      accounts: [account],
      accountFolders: [{ account, folders: [inbox] }],
      emails: [email("e1", "Secret subject")],
    }));
    vi.mocked(api.listAccounts).mockReturnValue(new Promise(() => {}));

    const { result } = renderHook(() => useMailClient());

    expect(localStorage.getItem(LEGACY_SNAPSHOT_KEY)).toBeNull();
    expect(result.current.emails).toEqual([]);
    expect(result.current.isBootstrappingAccounts).toBe(true);
  });
});
