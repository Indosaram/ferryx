import { useState, useEffect, useCallback, useRef, useMemo } from "react";
import * as api from "../api";
import i18next from "i18next";
import { useOptimisticMutation } from "./useOptimisticMutation";
import { isMailAuthError, mailErrorMessage } from "../mail_errors";
import { MAIL_RETIRED_STORAGE_KEYS } from "@/lib/storageKeys";
import { emitMailUpdated, emitMailRollback } from "./usePopoutWindow";
import type {
  AccountSummary,
  EmailDetail,
  EmailSummary,
  FolderType,
  MailboxSelection,
  AccountFolders,
} from "../types";

// Per-account offset tracking for aggregate mode pagination
export type AggregateOffsets = Record<string, number>;

// Result from a single account's email fetch in aggregate mode
export interface AggregateAccountResult {
  accountId: string;
  emails: EmailSummary[];
  folderId: string;
}

export interface MailAuthRecoveryError {
  emailId: string;
  message: string;
}


// The Maho UI painted the last landing view from a localStorage snapshot that held the
// subjects, senders and snippets of 50 inbox emails in plain text outside the mail store.
// Mail content is no longer persisted there (F12); a snapshot an older build left behind is
// deleted on the first open.
interface MailListSnapshot {
  accounts: AccountSummary[];
  accountFolders: AccountFolders[];
  emails: EmailSummary[];
}

const LANDING_SELECTION: MailboxSelection = { type: "aggregate", folderType: "Inbox" };

function readMailListSnapshot(): MailListSnapshot | null {
  try {
    for (const key of MAIL_RETIRED_STORAGE_KEYS) localStorage.removeItem(key);
  } catch {
    // Storage unavailable: nothing was persisted either.
  }
  return null;
}

/**
 * The per-folder unread change of flipping `ids` to `isRead` (only emails whose state actually
 * changes count), so folder badges and the tray count follow local read/unread actions instead
 * of drifting until the next folder reload.
 */
export function unreadDeltas(
  emails: readonly Pick<EmailSummary, "id" | "folder_id" | "is_read">[],
  ids: readonly string[],
  isRead: boolean,
): Map<string, number> {
  const wanted = new Set(ids);
  const deltas = new Map<string, number>();
  for (const email of emails) {
    if (!wanted.has(email.id) || email.is_read === isRead) continue;
    wanted.delete(email.id);
    deltas.set(email.folder_id, (deltas.get(email.folder_id) ?? 0) + (isRead ? -1 : 1));
  }
  return deltas;
}

export function applyUnreadDeltas(accountFolders: AccountFolders[], deltas: ReadonlyMap<string, number>): AccountFolders[] {
  if (deltas.size === 0) return accountFolders;
  return accountFolders.map((entry) => {
    if (!entry.folders.some((folder) => deltas.has(folder.id))) return entry;
    return {
      ...entry,
      folders: entry.folders.map((folder) => {
        const delta = deltas.get(folder.id);
        return delta ? { ...folder, unread_count: Math.max(0, folder.unread_count + delta) } : folder;
      }),
    };
  });
}

/**
 * Sorts emails by `date` descending using a single-pass Schwartzian transform
 * (`Date.parse` once per email instead of `2 * N log N` `new Date()` allocations).
 */
export function sortEmailsByDateDesc(emails: readonly EmailSummary[]): EmailSummary[] {
  if (emails.length <= 1) return emails.length === 0 ? [] : [emails[0]];
  const keyed = new Array<{ email: EmailSummary; ts: number; index: number }>(emails.length);
  for (let i = 0; i < emails.length; i++) {
    const email = emails[i];
    const ts = Date.parse(email.date);
    keyed[i] = { email, ts: Number.isNaN(ts) ? 0 : ts, index: i };
  }
  keyed.sort((a, b) => (b.ts - a.ts) || (a.index - b.index));
  const out = new Array<EmailSummary>(keyed.length);
  for (let i = 0; i < keyed.length; i++) {
    out[i] = keyed[i].email;
  }
  return out;
}

/** Removes all emails whose `id` is in `ids` in O(N + K) time. */
export function removeEmailsFromList(
  prev: EmailSummary[],
  ids: readonly string[],
): EmailSummary[] {
  if (ids.length === 0 || prev.length === 0) return prev;
  const idSet = new Set(ids);
  const next = prev.filter((email) => !idSet.has(email.id));
  return next.length === prev.length ? prev : next;
}

/**
 * Restores previously removed rows back to their original indices in O(N + K log K) time
 * (exact order & dedup parity with sequential `splice(Math.min(row.index, next.length), 0, row.email)`).
 */
export function restoreEmailsIntoList(
  prev: EmailSummary[],
  rows: readonly { email: EmailSummary; index: number }[],
): EmailSummary[] {
  if (rows.length === 0) return prev;
  const seen = new Set<string>();
  for (let i = 0; i < prev.length; i++) {
    seen.add(prev[i].id);
  }
  const sorted = [...rows].sort((a, b) => a.index - b.index);
  const out: EmailSummary[] = [];
  let p = 0;
  for (let i = 0; i < sorted.length; i++) {
    const row = sorted[i];
    if (seen.has(row.email.id)) continue;
    seen.add(row.email.id);
    const targetIdx = Math.max(0, row.index);
    while (out.length < targetIdx && p < prev.length) {
      out.push(prev[p++]);
    }
    if (targetIdx < out.length) {
      out.splice(targetIdx, 0, row.email);
    } else {
      out.push(row.email);
    }
  }
  while (p < prev.length) {
    out.push(prev[p++]);
  }
  return out;
}

/** Patches matching emails in O(N + K) time, preserving untouched row references. */
export function patchEmailsInList(
  prev: EmailSummary[],
  ids: readonly string[],
  patch: Partial<Pick<EmailSummary, "is_read" | "is_starred">>,
): EmailSummary[] {
  if (ids.length === 0 || prev.length === 0) return prev;
  const idSet = new Set(ids);
  return prev.map((email) => (idSet.has(email.id) ? { ...email, ...patch } : email));
}

export function useMailClient(onError?: (message: string) => void) {
  const [snapshot] = useState(readMailListSnapshot);
  const [accounts, setAccounts] = useState<AccountSummary[]>(snapshot?.accounts ?? []);
  const [accountFolders, setAccountFolders] = useState<AccountFolders[]>(snapshot?.accountFolders ?? []);
  const accountFoldersRef = useRef(accountFolders);
  accountFoldersRef.current = accountFolders;
  const [folderReloadVersion, setFolderReloadVersion] = useState(0);
  const [selection, setSelection] = useState<MailboxSelection>(snapshot ? LANDING_SELECTION : null);
  const [emails, setEmails] = useState<EmailSummary[]>(snapshot?.emails ?? []);
  const [selectedEmail, setSelectedEmail] = useState<EmailDetail | null>(null);
  const [authRecoveryError, setAuthRecoveryError] = useState<MailAuthRecoveryError | null>(null);
  const [emailLoading, setEmailLoading] = useState(false);
  const [loading, setLoading] = useState(false);
  const [isBootstrappingAccounts, setIsBootstrappingAccounts] = useState(snapshot === null);
  // A snapshot paints stale folders; reload them once the live accounts land.
  const revalidateFoldersRef = useRef(snapshot !== null);
  const accountsFetchedRef = useRef(false);
  const [error, setError] = useState<string | null>(null);
  const [hasMore, setHasMore] = useState(true);
  
  // Per-account offsets for aggregate mode pagination
  const [aggregateOffsets, setAggregateOffsets] = useState<AggregateOffsets>({});

  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  const selectingRef = useRef<string | null>(null);
  const loadedSelectionRef = useRef<MailboxSelection>(null);
  const listGenerationRef = useRef(0);
  const folderLoadGenerationRef = useRef(0);
  useEffect(() => {
    ++listGenerationRef.current;
    return () => { ++listGenerationRef.current; };
  }, [selection, accounts, folderReloadVersion]);
  const emailsRef = useRef(emails);
  emailsRef.current = emails;
  const markReadTimerRef = useRef<any>(null);
  const deletedEmailsCacheRef = useRef<Map<string, { email: EmailSummary; index: number; selectedDetail: EmailDetail | null }>>(new Map());

  useEffect(() => {
    return () => {
      if (markReadTimerRef.current) {
        clearTimeout(markReadTimerRef.current);
      }
    };
  }, []);

  const reportError = useCallback(
    (fallbackMessage: string, err: unknown) => {
      const message = err instanceof Error ? err.message : fallbackMessage;
      setError(message);
      onErrorRef.current?.(message);
    },
    [],
  );

  // Derived state for backward compatibility
  const selectedAccountId = useMemo(() => {
    if (selection?.type === "child") {
      return selection.accountId;
    }
    return null;
  }, [selection]);

  const selectedFolderId = useMemo(() => {
    if (selection?.type === "child") {
      return selection.folderId;
    }
    return null;
  }, [selection]);

  const selectedFolderType = useMemo(() => {
    if (selection?.type === "aggregate") {
      return selection.folderType;
    }
    if (selection?.type === "child") {
      const af = accountFolders.find((af) => af.account.id === selection.accountId);
      const folder = af?.folders.find((f) => f.id === selection.folderId);
      return folder?.folder_type ?? null;
    }
    return null;
  }, [selection, accountFolders]);

  // Flat folders for backward compatibility with existing UI
  const folders = useMemo(() => {
    return accountFolders.flatMap((af) =>
      Array.isArray(af.folders) ? af.folders : [],
    );
  }, [accountFolders]);

  const loadAccounts = useCallback(async (options?: { bootstrap?: boolean }) => {
    const isBootstrap = options?.bootstrap ?? false;

    try {
      setLoading(true);
      if (isBootstrap && !revalidateFoldersRef.current) {
        setIsBootstrappingAccounts(true);
      }
      setError(null);
      const result = await api.listAccounts();
      accountsFetchedRef.current = true;
      setAccounts(result);
      if (result.length === 0) {
        revalidateFoldersRef.current = false;
        setSelection(null);
        accountFoldersRef.current = [];
        setAccountFolders([]);
        setEmails([]);
        setSelectedEmail(null);
        return;
      }
    } catch (err) {
      reportError(i18next.t("app.errors.loadAccounts"), err);
    } finally {
      setLoading(false);
      if (isBootstrap) {
        setIsBootstrappingAccounts(false);
      }
    }
  }, [reportError]);

  const loadAllFolders = useCallback(async () => {
    if (accounts.length === 0) return;
    // Overlapping loads (several arrivals, a sync event and a manual refresh) finish in any
    // order; only the newest one may publish, so an older answer never overwrites a newer one.
    const generation = ++folderLoadGenerationRef.current;
    try {
      setError(null);
      // Accounts load independently, so they run together while preserving account order and per-account error isolation.
      const results: AccountFolders[] = await Promise.all(
        accounts.map(async (account): Promise<AccountFolders> => {
          try {
            const listResult = await api.listFolders(account.id);
            const folders = Array.isArray(listResult) ? listResult : [];
            return { account, folders };
          } catch (err) {
            if (generation === folderLoadGenerationRef.current) {
              reportError(i18next.t("app.errors.loadFoldersFor", { email: account.email }), err);
            }
            return { account, folders: [] };
          }
        }),
      );

      if (generation !== folderLoadGenerationRef.current) return;
      accountFoldersRef.current = results;
      setAccountFolders(results);
      setFolderReloadVersion((v) => v + 1);

      // Auto-select aggregate Inbox if nothing selected
      setSelection((prev) => {
        if (prev) return prev;
        return { type: "aggregate", folderType: "Inbox" };
      });
    } catch (err) {
      reportError(i18next.t("app.errors.loadFolders"), err);
    }
  }, [accounts, reportError]);

  const syncAllFolders = useCallback(async () => {
    if (accounts.length === 0) return;

    try {
      setLoading(true);
      setError(null);

      // Accounts sync independently, so they run together; results keep the account order.
      const results: AccountFolders[] = await Promise.all(accounts.map(async (account): Promise<AccountFolders> => {
        try {
          await api.syncFolders(account.id);
          const listResult = await api.listFolders(account.id);
          const folders = Array.isArray(listResult) ? listResult : [];
          return { account, folders };
        } catch (err) {
          reportError(i18next.t("app.errors.syncFoldersFor", { email: account.email }), err);

          try {
            const listResult = await api.listFolders(account.id);
            const folders = Array.isArray(listResult) ? listResult : [];
            return { account, folders };
          } catch (listErr) {
            reportError(i18next.t("app.errors.loadFoldersFor", { email: account.email }), listErr);
            return { account, folders: [] };
          }
        }
      }));

      accountFoldersRef.current = results;
      setAccountFolders(results);
      setFolderReloadVersion((v) => v + 1);

      setSelection((prev) => {
        if (prev) return prev;
        return { type: "aggregate", folderType: "Inbox" };
      });
    } catch (err) {
      reportError(i18next.t("app.errors.syncFolders"), err);
    } finally {
      setLoading(false);
    }
  }, [accounts, reportError]);

  // Load emails for aggregate selection (parallel across accounts)
  // Uses per-account offsets to ensure correct pagination
  const loadAggregateEmails = useCallback(
    async (
      folderType: FolderType,
      limitPerAccount: number | AggregateOffsets,
      offsets: AggregateOffsets,
      isCurrent: () => boolean = () => true,
    ): Promise<{ results: AggregateAccountResult[]; hasMore: boolean }> => {
      const targets: { accountId: string; folderId: string }[] = [];

      for (const af of accountFoldersRef.current) {
        const folder = af.folders.find((f) => f.folder_type === folderType);
        if (folder) {
          targets.push({ accountId: af.account.id, folderId: folder.id });
        }
      }

      if (targets.length === 0) {
        return { results: [], hasMore: false };
      }

      // Parallel fetch from all accounts using their individual offsets
      const results = await Promise.allSettled(
        targets.map((t) =>
          api
            .listEmails(
              t.accountId,
              t.folderId,
              typeof limitPerAccount === "number"
                ? limitPerAccount
                : Math.max(50, limitPerAccount[t.accountId] ?? 0),
              offsets[t.accountId] ?? 0,
            )
            .then((emails): AggregateAccountResult => ({
              accountId: t.accountId,
              folderId: t.folderId,
              emails,
            })),
        ),
      );

      const accountResults: AggregateAccountResult[] = [];
      let hasMoreResults = false;

      results.forEach((result) => {
        if (result.status === "fulfilled") {
          accountResults.push(result.value);
          const limit = typeof limitPerAccount === "number"
            ? limitPerAccount
            : Math.max(50, limitPerAccount[result.value.accountId] ?? 0);
          if (result.value.emails.length === limit) {
            hasMoreResults = true;
          }
        } else if (isCurrent()) {
          reportError(i18next.t("app.failedToLoadEmails"), result.reason);
        }
      });

      return { results: accountResults, hasMore: hasMoreResults };
    },
    // Re-create only on explicit folder reloads (loadAllFolders/syncAllFolders),
    // not on local unread-delta patches (applyUnreadDeltas).
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [folderReloadVersion, reportError],
  );

  // Reset aggregate offsets when selection changes or accountFolders change materially
  const selectionKey = selection?.type === "aggregate" ? selection.folderType : null;
  useEffect(() => {
    if (selection?.type === "aggregate") {
      // Reset offsets when entering aggregate mode or changing folder type
      setAggregateOffsets({});
    }
  }, [selectionKey]);

  // Main email loading effect based on selection
  useEffect(() => {
    if (!selection) return;
    // Snapshot folders may be stale and the helper may still be starting; the
    // list is refreshed once live folders replace them (loadAggregateEmails
    // changes identity and re-runs this effect).
    if (revalidateFoldersRef.current) return;

    let cancelled = false;

    const init = async () => {
      const selectionChanged = loadedSelectionRef.current !== selection;
      loadedSelectionRef.current = selection;
      try {
        if (selectionChanged) setLoading(true);
        // A sync failure reported just before this reload stays up until the user dismisses it or
        // the next sync succeeds; only a new selection starts from a clean slate.
        if (selectionChanged) setError(null);
        if (selectionChanged) setSelectedEmail(null);
        const limit = selectionChanged ? 50 : Math.max(50, emailsRef.current.length);

        if (selection.type === "aggregate") {
          const loadedPerAccount: AggregateOffsets = {};
          if (!selectionChanged) {
            for (const email of emailsRef.current) {
              loadedPerAccount[email.account_id] =
                (loadedPerAccount[email.account_id] ?? 0) + 1;
            }
          }
          // Aggregate mode: load from all accounts with matching folder type
          // Use empty offsets (all start at 0) for initial load
          const { results, hasMore: more } = await loadAggregateEmails(
            selection.folderType,
            loadedPerAccount,
            {},
          );
          if (cancelled) return;

          // Merge and sort all emails by date descending
          const allEmails = sortEmailsByDateDesc(results.flatMap((r) => r.emails));

          // Initialize offsets based on actual emails returned per account
          const initialOffsets: AggregateOffsets = {};
          results.forEach((r) => {
            initialOffsets[r.accountId] = r.emails.length;
          });

          setEmails(allEmails);
          setAggregateOffsets(initialOffsets);
          setHasMore(more);
        } else {
          // Child mode: specific account/folder
          const cached = await api.listEmails(
            selection.accountId,
            selection.folderId,
            limit,
            0,
          );
          if (cancelled) return;
          setEmails(cached);
          setHasMore(cached.length === limit);
        }
      } catch (err) {
        if (!cancelled) reportError(i18next.t("app.failedToLoadEmails"), err);
      } finally {
        if (!cancelled) setLoading(false);
      }
    };

    void init();

    return () => {
      cancelled = true;
    };
  }, [selection, folderReloadVersion, loadAggregateEmails, reportError]);

  const loadMoreEmails = useCallback(async () => {
    if (!selection || loading) return;
    const generation = listGenerationRef.current;
    const isCurrent = () => generation === listGenerationRef.current;

    try {
      setLoading(true);

      if (selection.type === "aggregate") {
        // Aggregate mode: use per-account offsets for correct pagination
        const { results, hasMore: more } = await loadAggregateEmails(
          selection.folderType,
          50,
          aggregateOffsets,
          isCurrent,
        );
        if (!isCurrent()) return;

        // Merge new emails with existing, deduplicate by id, and sort by date
        setEmails((prev) => {
          const existingIds = new Set(prev.map((e) => e.id));
          const newEmails = results.flatMap((r) =>
            r.emails.filter((e) => !existingIds.has(e.id)),
          );
          return sortEmailsByDateDesc([...prev, ...newEmails]);
        });

        // Advance offsets for each account based on actual emails returned
        setAggregateOffsets((prev) => {
          const next = { ...prev };
          results.forEach((r) => {
            next[r.accountId] = (next[r.accountId] ?? 0) + r.emails.length;
          });
          return next;
        });

        setHasMore(more);
      } else {
        // Child mode: use simple offset based on current email count (unchanged behavior)
        const result = await api.listEmails(
          selection.accountId,
          selection.folderId,
          50,
          emails.length,
        );
        if (!isCurrent()) return;
        // New mail arriving between pages shifts the offset, so a page can repeat rows the
        // list already shows; keep one row per id.
        setEmails((prev) => {
          const existingIds = new Set(prev.map((e) => e.id));
          const fresh = result.filter((e) => !existingIds.has(e.id));
          return sortEmailsByDateDesc([...prev, ...fresh]);
        });
        setHasMore(result.length === 50);
      }
    } catch (err) {
      if (isCurrent()) reportError(i18next.t("app.errors.loadMoreEmails"), err);
    } finally {
      if (isCurrent()) setLoading(false);
    }
  }, [
    selection,
    emails.length,
    loading,
    loadAggregateEmails,
    aggregateOffsets,
    reportError,
  ]);

  const selectEmail = useCallback(
    async (emailId: string) => {
      if (markReadTimerRef.current) {
        clearTimeout(markReadTimerRef.current);
        markReadTimerRef.current = null;
      }

      selectingRef.current = emailId;
      try {
        setEmailLoading(true);
        setAuthRecoveryError(null);
        const detail = await api.getEmail(emailId);
        
        if (selectingRef.current !== emailId) return;
        
        setSelectedEmail(detail);
        
        if (!detail.email.is_read) {
          markReadTimerRef.current = setTimeout(async () => {
            try {
              await api.markRead(emailId);
              // The read is server-confirmed whether or not the email is still selected.
              const deltas = unreadDeltas([detail.email], [emailId], true);
              setAccountFolders((prev) => applyUnreadDeltas(prev, deltas));
              if (selectingRef.current === emailId) {
                setEmails((prev) =>
                  prev.map((e) => (e.id === emailId ? { ...e, is_read: true } : e)),
                );
                setSelectedEmail((prev) => {
                  if (prev && prev.email.id === emailId) {
                    return {
                      ...prev,
                      email: { ...prev.email, is_read: true },
                    };
                  }
                  return prev;
                });
              }
            } catch (err) {
              console.error("Failed to mark email as read", err);
            }
          }, 2000);
        }
      } catch (err) {
        if (selectingRef.current === emailId) {
          const message = mailErrorMessage(err, i18next.t("app.errors.loadEmail"));
          if (isMailAuthError(err)) {
            setError(null);
            setAuthRecoveryError({ emailId, message });
          } else {
            reportError(i18next.t("app.errors.loadEmail"), err);
          }
        }
      } finally {
        if (selectingRef.current === emailId) {
          setEmailLoading(false);
        }
      }
    },
    [reportError],
  );

  const syncCurrentFolder = useCallback(async () => {
    if (!selection) return;
    const generation = listGenerationRef.current;
    const isCurrent = () => generation === listGenerationRef.current;

    try {
      setLoading(true);
      setError(null);

      if (selection.type === "aggregate") {
        // For aggregate, sync all matching folders and reload
        const targets: { accountId: string; folderId: string }[] = [];
        for (const af of accountFoldersRef.current) {
          const folder = af.folders.find((f) => f.folder_type === selection.folderType);
          if (folder) {
            targets.push({ accountId: af.account.id, folderId: folder.id });
          }
        }

        const results = await Promise.allSettled(
          targets.map((t) => api.syncFolder(t.accountId, t.folderId)),
        );
        if (!isCurrent()) return;

        let allEmails: EmailSummary[] = [];
        // Keep pagination offsets in step with the rows now loaded so the
        // next loadMoreEmails continues after them instead of from 0.
        const syncedOffsets: AggregateOffsets = {};
        // An account whose sync failed keeps the rows it already showed, and the failure is reported.
        const failedAccounts = new Set<string>();
        results.forEach((result, index) => {
          if (result.status === "fulfilled") {
            allEmails = allEmails.concat(result.value);
            syncedOffsets[targets[index].accountId] = result.value.length;
          } else {
            failedAccounts.add(targets[index].accountId);
            reportError(i18next.t("app.errors.syncFolder"), result.reason);
          }
        });
        if (failedAccounts.size > 0) {
          const kept = emailsRef.current.filter((email) => failedAccounts.has(email.account_id));
          allEmails = allEmails.concat(kept);
          for (const accountId of failedAccounts) {
            syncedOffsets[accountId] = kept.filter((email) => email.account_id === accountId).length;
          }
        }

        setEmails(sortEmailsByDateDesc(allEmails));
        setAggregateOffsets(syncedOffsets);
      } else {
        const result = await api.syncFolder(selection.accountId, selection.folderId);
        if (!isCurrent()) return;
        setEmails(result);
      }
    } catch (err) {
      if (isCurrent()) reportError(i18next.t("app.errors.syncFolder"), err);
    } finally {
      if (isCurrent()) setLoading(false);
    }
  }, [selection, reportError]);

  const deleteEmailMutation = useOptimisticMutation<string, void>({
    mutate: async (emailId) => {
      await api.deleteEmail(emailId);
      void emitMailUpdated(emailId, "delete");
    },
    applyOptimistic: (emailId) => {
      const idx = emails.findIndex((e) => e.id === emailId);
      if (idx !== -1) {
        const email = emails[idx];
        const selectedDetail = selectedEmail?.email.id === emailId ? selectedEmail : null;
        deletedEmailsCacheRef.current.set(emailId, { email, index: idx, selectedDetail });
      }

      setEmails((prev) => prev.filter((e) => e.id !== emailId));
      if (selectedEmail?.email.id === emailId) {
        setSelectedEmail(null);
      }
    },
    rollback: (emailId) => {
      const cached = deletedEmailsCacheRef.current.get(emailId);
      if (cached) {
        setEmails((prev) => {
          const next = [...prev];
          next.splice(cached.index, 0, cached.email);
          return next;
        });
        if (cached.selectedDetail) {
          setSelectedEmail(cached.selectedDetail);
        }
        deletedEmailsCacheRef.current.delete(emailId);
      }
      void emitMailRollback(emailId, "delete");
    },
    onSuccess: (_data, emailId) => {
      deletedEmailsCacheRef.current.delete(emailId);
    },
  });

  const handleDeleteEmail = useCallback(
    async (emailId: string) => {
      await deleteEmailMutation.execute(emailId);
    },
    [deleteEmailMutation],
  );

  const toggleStarMutation = useOptimisticMutation<string, void>({
    mutate: async (emailId) => {
      await api.toggleStar(emailId);
      void emitMailUpdated(emailId, "toggleStar");
    },
    applyOptimistic: (emailId) => {
      setEmails((prev) =>
        prev.map((e) =>
          e.id === emailId ? { ...e, is_starred: !e.is_starred } : e,
        ),
      );
      setSelectedEmail((prev) => {
        if (prev && prev.email.id === emailId) {
          return {
            ...prev,
            email: { ...prev.email, is_starred: !prev.email.is_starred },
          };
        }
        return prev;
      });
    },
    rollback: (emailId) => {
      setEmails((prev) =>
        prev.map((e) =>
          e.id === emailId ? { ...e, is_starred: !e.is_starred } : e,
        ),
      );
      setSelectedEmail((prev) => {
        if (prev && prev.email.id === emailId) {
          return {
            ...prev,
            email: { ...prev.email, is_starred: !prev.email.is_starred },
          };
        }
        return prev;
      });
      void emitMailRollback(emailId, "toggleStar");
    },
  });

  const handleToggleStar = useCallback(
    async (emailId: string) => {
      await toggleStarMutation.execute(emailId);
    },
    [toggleStarMutation],
  );

  const clearSelectedEmail = useCallback(() => {
    selectingRef.current = null;
    if (markReadTimerRef.current) clearTimeout(markReadTimerRef.current);
    setSelectedEmail(null);
    setAuthRecoveryError(null);
    setEmailLoading(false);
  }, []);

  const removeEmails = useCallback((ids: string[]) => {
    if (ids.length === 0) return;
    const idSet = new Set(ids);
    setEmails((prev) => prev.filter((email) => !idSet.has(email.id)));
    setSelectedEmail((prev) => (prev && idSet.has(prev.email.id) ? null : prev));
  }, []);

  /** Puts back rows taken out by `removeEmails` (an undone archive/delete), at their old places. */
  const restoreEmails = useCallback((rows: readonly { email: EmailSummary; index: number }[]) => {
    setEmails((prev) => restoreEmailsIntoList(prev, rows));
  }, []);

  // Applies a server-confirmed read/star change to the loaded list and the
  // open email. An explicit read-state change supersedes the pending
  // auto-mark-read timer so "mark unread" is not reverted two seconds later.
  const patchEmails = useCallback((ids: string[], patch: Partial<Pick<EmailSummary, "is_read" | "is_starred">>) => {
    if (ids.length === 0) return;
    const idSet = new Set(ids);
    if (patch.is_read !== undefined && selectingRef.current && idSet.has(selectingRef.current) && markReadTimerRef.current) {
      clearTimeout(markReadTimerRef.current);
      markReadTimerRef.current = null;
    }
    if (patch.is_read !== undefined) {
      const deltas = unreadDeltas(emailsRef.current, ids, patch.is_read);
      setAccountFolders((prev) => applyUnreadDeltas(prev, deltas));
    }
    setEmails((prev) => prev.map((email) => (idSet.has(email.id) ? { ...email, ...patch } : email)));
    setSelectedEmail((prev) => (prev && idSet.has(prev.email.id) ? { ...prev, email: { ...prev.email, ...patch } } : prev));
  }, []);

  // Selection change handlers
  const selectAggregate = useCallback((folderType: FolderType) => {
    setSelection({ type: "aggregate", folderType });
    setSelectedEmail(null);
  }, []);

  const selectChild = useCallback((accountId: string, folderId: string) => {
    setSelection({ type: "child", accountId, folderId });
    setSelectedEmail(null);
  }, []);

  // Backward compatibility: changeAccount clears to aggregate Inbox for that account's context
  const changeAccount = useCallback(
    (accountId: string) => {
      const af = accountFoldersRef.current.find((a) => a.account.id === accountId);
      const inbox = af?.folders.find((f) => f.folder_type === "Inbox");
      if (inbox) {
        setSelection({ type: "child", accountId, folderId: inbox.id });
      } else if (af && af.folders.length > 0) {
        setSelection({ type: "child", accountId, folderId: af.folders[0].id });
      }
      setSelectedEmail(null);
    },
    [],
  );

  // Backward compatibility: changeFolder tries to find in current context
  const changeFolder = useCallback(
    (folderId: string) => {
      // Find which account has this folder
      for (const af of accountFoldersRef.current) {
        const folder = af.folders.find((f) => f.id === folderId);
        if (folder) {
          setSelection({ type: "child", accountId: af.account.id, folderId });
          setSelectedEmail(null);
          return;
        }
      }
    },
    [],
  );

  // Initial load
  useEffect(() => {
    void loadAccounts({ bootstrap: true });
  }, [loadAccounts]);

  // The app shell only loads folders when none are shown, which a snapshot
  // defeats; refresh them here once the live account list has arrived.
  useEffect(() => {
    if (!revalidateFoldersRef.current || !accountsFetchedRef.current) return;
    revalidateFoldersRef.current = false;
    void loadAllFolders();
  }, [accounts, loadAllFolders]);

  return useMemo(() => ({
    // Core state
    accounts,
    accountFolders,
    selection,
    emails,
    selectedEmail,
    authRecoveryError,
    emailLoading,
    loading,
    isBootstrappingAccounts,
    error,
    hasMore,

    // Backward compatible derived state
    selectedAccountId,
    selectedFolderId,
    selectedFolderType,
    folders,

    // Actions
    clearSelectedEmail,
    removeEmails,
    restoreEmails,
    patchEmails,
    loadAccounts,
    loadAllFolders,
    syncAllFolders,
    loadMoreEmails,
    selectEmail,
    syncCurrentFolder,
    deleteEmail: handleDeleteEmail,
    toggleStar: handleToggleStar,

    // Selection actions
    selectAggregate,
    selectChild,
    changeAccount,
    changeFolder,
    clearError: () => setError(null),
    clearAuthRecoveryError: () => setAuthRecoveryError(null),
  }), [
    accounts,
    accountFolders,
    selection,
    emails,
    selectedEmail,
    authRecoveryError,
    emailLoading,
    loading,
    isBootstrappingAccounts,
    error,
    hasMore,
    selectedAccountId,
    selectedFolderId,
    selectedFolderType,
    folders,
    loadAccounts,
    clearSelectedEmail,
    removeEmails,
    restoreEmails,
    patchEmails,
    loadAllFolders,
    syncAllFolders,
    loadMoreEmails,
    selectEmail,
    syncCurrentFolder,
    handleDeleteEmail,
    handleToggleStar,
    selectAggregate,
    selectChild,
    changeAccount,
    changeFolder,
  ]);
}
