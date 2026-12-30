import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { getMailItem, MAIL_INBOX_MODE_STORAGE_KEY, MAIL_SEARCH_HISTORY_STORAGE_KEY, setMailItem } from "@/lib/storageKeys";
import { measureElement, useVirtualizer } from "@tanstack/react-virtual";
import {
  Archive,
  BellRing,
  Cloud,
  Mail,
  MailOpen,
  Star,
  Paperclip,
  Search,
  Sparkles,
  Loader2,
  Trash2,
  CheckCircle2,
  Pin,
  Clock,
  CheckSquare,
  Square,
  X,
  Bookmark,
  PenLine,
  RefreshCw,
  MoreHorizontal,
} from "lucide-react";
import { EmptyState } from "../common/EmptyState";
import { LiveRegion } from "../common/LiveRegion";
import { ContextMenu } from "../common/ContextMenu";
import { SwipeableRow } from "../common/SwipeableRow";
import { DraggableEmail } from "../common/DragDrop";
import { AdvancedSearchPanel, type SearchFilters } from "../common/AdvancedSearchPanel";
import { SearchAutocomplete } from "../common/SearchAutocomplete";
import { GatekeeperBanner } from "../inbox/GatekeeperBanner";
import { SmartInboxList, type SmartSectionKey } from "../inbox/SmartInboxList";
import * as api from "../../api";
import { useAccountCapabilities } from "../../hooks/useAccountCapabilities";
import type { AccountSummary, EmailSummary, SearchResult, SmartCategory } from "../../types";
import { displayFor, useAccountDisplay } from "../../account_display";
import { errorToastMessage, useToast } from "../ui/Toast";
import { useConfirm } from "../ui/ConfirmDialog";
import { Avatar } from "../ui/Avatar";
import { Badge } from "../ui/Badge";
import { EmailListSkeleton } from "../ui/Skeleton";
import { Select } from "../ui/Select";
import { formatRelativeDate } from "../ui/utils";
import { useTranslation } from "react-i18next";
import i18n from "i18next";
import { useIsMobile } from "../../utils/platform";
import { cn } from "../../lib/utils";
import { isMailAuthError, mailErrorMessage } from "../../mail_errors";
import { deleteOrConfirmPermanent } from "../../delete_flow";
import { usePullToRefresh } from "../../hooks/usePullToRefresh";
import { useLongPress } from "../../hooks/useLongPress";
import { useVirtualKeyboard } from "../../hooks/useVirtualKeyboard";
import { emitMailUpdated, emitMailUpdatedBatch } from "../../hooks/usePopoutWindow";

type SearchScope = "current" | "all";

const SEARCH_HISTORY_STORAGE_KEY = MAIL_SEARCH_HISTORY_STORAGE_KEY;
const SEARCH_HISTORY_LIMIT = 8;

interface SearchScopeOption {
  value: SearchScope;
  label: string;
}

interface RecentSearchEntry {
  query: string;
  filters: SearchFilters;
}

interface SearchTip {
  id: string;
  label: string;
  description: string;
  query?: string;
  filters?: SearchFilters;
}

const HIGHLIGHT_CLASS_NAME = "rounded-sm bg-primary/15 px-0.5 text-foreground";

function isAuthRelatedError(error: unknown) {
  return isMailAuthError(error);
}

export type EmailStatePatch = Partial<Pick<EmailSummary, "is_read" | "is_starred">>;

function patchEmailsInSearchResult(current: SearchResult | null, emailIds: Iterable<string>, patch: EmailStatePatch) {
  if (!current) {
    return current;
  }

  const ids = new Set(emailIds);
  return {
    ...current,
    emails: current.emails.map((email) => (ids.has(email.id) ? { ...email, ...patch } : email)),
  };
}

/** Serializes advanced filters into the search operators the backend parses. */
function buildSavedSearchQuery(query: string, filters: SearchFilters) {
  const quote = (value: string) => (/\s/.test(value) ? `"${value}"` : value);
  const parts = [query.trim()];
  if (filters.from) parts.push(`from:${quote(filters.from)}`);
  if (filters.to) parts.push(`to:${quote(filters.to)}`);
  if (filters.hasAttachment) parts.push("has:attachment");
  if (filters.isUnread) parts.push("is:unread");
  if (filters.isStarred) parts.push("is:starred");
  if (filters.dateFrom) parts.push(`after:${filters.dateFrom}`);
  if (filters.dateTo) parts.push(`before:${filters.dateTo}`);
  return parts.filter(Boolean).join(" ");
}

type EnqueueRetry = (accountId: string, action: () => Promise<void>, label: string) => void;

function escapeRegExp(value: string) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

let cachedHighlightQuery = "";
let cachedHighlightRegex: RegExp | null = null;

function getHighlightRegex(query: string): RegExp | null {
  if (!query) return null;
  if (query !== cachedHighlightQuery) {
    cachedHighlightQuery = query;
    cachedHighlightRegex = new RegExp(escapeRegExp(query), "gi");
  }
  return cachedHighlightRegex;
}

export function highlightText(text: string, query: string | RegExp | null) {
  if (!text || !query) {
    return text;
  }

  const regex = typeof query === "string" ? getHighlightRegex(query) : query;
  if (!regex) {
    return text;
  }
  regex.lastIndex = 0;

  let match = regex.exec(text);
  if (!match) {
    return text;
  }

  const parts: React.ReactNode[] = [];
  let lastIndex = 0;
  let index = 0;

  while (match !== null) {
    const start = match.index;
    const matchedText = match[0];
    if (matchedText.length === 0) break;
    const end = start + matchedText.length;

    if (start > lastIndex) {
      parts.push(text.slice(lastIndex, start));
    }

    parts.push(
      <span key={`${matchedText}-${start}-${index}`} className={HIGHLIGHT_CLASS_NAME}>
        {matchedText}
      </span>,
    );

    lastIndex = end;
    index += 1;
    match = regex.exec(text);
  }

  if (lastIndex < text.length) {
    parts.push(text.slice(lastIndex));
  }

  return parts;
}

function formatSearchCount(totalCount: number) {
  return i18n.t("search.resultCount", { count: totalCount });
}

/**
 * Moves each folder's emails to it concurrently. `archived` gains the ids of every folder whose
 * move succeeded, in map order; the first failure, if any, is returned for the caller to report.
 */
async function archiveByTarget(idsByTarget: ReadonlyMap<string, string[]>, archived: string[]) {
  const groups = Array.from(idsByTarget);
  const results = await Promise.allSettled(
    groups.map(([targetFolderId, ids]) => api.batchMove({ email_ids: ids, target_folder_id: targetFolderId })),
  );
  let failure: PromiseRejectedResult | undefined;
  results.forEach((result, index) => {
    if (result.status === "fulfilled") archived.push(...groups[index][1]);
    else failure ??= result;
  });
  return failure;
}

const NOOP_RESTORE = () => {};

/**
 * Restores removed search-result rows at their original indices in a single O(N + K) merge pass
 * without duplicating rows that are already present.
 */
export function restoreSearchResultRows(
  current: SearchResult | null,
  removedRows: ReadonlyArray<{ index: number; email: EmailSummary }>,
): SearchResult | null {
  if (!current || removedRows.length === 0) {
    return current;
  }

  const existingIds = new Set(current.emails.map((email) => email.id));
  const toInsert: Array<{ index: number; email: EmailSummary }> = [];
  for (const row of removedRows) {
    if (!existingIds.has(row.email.id)) {
      existingIds.add(row.email.id);
      toInsert.push(row);
    }
  }
  if (toInsert.length === 0) {
    return current;
  }

  toInsert.sort((a, b) => a.index - b.index);
  const next: EmailSummary[] = [];
  let curIdx = 0;
  let insIdx = 0;
  while (curIdx < current.emails.length || insIdx < toInsert.length) {
    if (
      insIdx < toInsert.length &&
      (curIdx >= current.emails.length || toInsert[insIdx].index <= next.length)
    ) {
      next.push(toInsert[insIdx].email);
      insIdx++;
    } else {
      next.push(current.emails[curIdx]);
      curIdx++;
    }
  }

  return {
    ...current,
    emails: next,
    total_count: current.total_count + toInsert.length,
  };
}

function removeEmailsFromSearchResult(current: SearchResult | null, emailIds: Iterable<string>) {
  if (!current) {
    return current;
  }

  const idsToRemove = emailIds instanceof Set ? emailIds : new Set(emailIds);
  const nextEmails = current.emails.filter((email) => !idsToRemove.has(email.id));
  const removedCount = current.emails.length - nextEmails.length;

  return {
    ...current,
    emails: nextEmails,
    total_count: Math.max(0, current.total_count - removedCount),
  };
}

/** The scope choices, named after what they search: the open mailbox, or all mail. */
function getSearchScopeOptions(mailboxLabel: string, accountId?: string, folderId?: string): SearchScopeOption[] {
  const options: SearchScopeOption[] = [{ value: "current", label: mailboxLabel }];

  if (accountId || folderId) {
    options.push({ value: "all", label: i18n.t("search.scopeAllMail") });
  }

  return options;
}

function resolveSearchScope(scope: SearchScope, accountId?: string, folderId?: string) {
  switch (scope) {
    case "all":
      return { accountId: undefined, folderId: undefined };
    case "current":
    default:
      return { accountId, folderId };
  }
}

function sanitizeSearchFilters(filters: SearchFilters): SearchFilters {
  const next: SearchFilters = {};

  if (filters.from?.trim()) {
    next.from = filters.from.trim();
  }
  if (filters.to?.trim()) {
    next.to = filters.to.trim();
  }
  if (filters.hasAttachment) {
    next.hasAttachment = true;
  }
  if (filters.isUnread) {
    next.isUnread = true;
  }
  if (filters.isStarred) {
    next.isStarred = true;
  }
  if (filters.dateFrom?.trim()) {
    next.dateFrom = filters.dateFrom.trim();
  }
  if (filters.dateTo?.trim()) {
    next.dateTo = filters.dateTo.trim();
  }

  return next;
}

function hasActiveSearchFilters(filters: SearchFilters) {
  return Object.keys(sanitizeSearchFilters(filters)).length > 0;
}

function getSearchMode(query: string) {
  const trimmed = query.trim();
  const naturalLanguage = trimmed.startsWith("?");
  const normalized = naturalLanguage ? trimmed.slice(1).trim() : trimmed;
  return { naturalLanguage, normalized };
}

function normalizeSearchQuery(query: string) {
  const { naturalLanguage, normalized } = getSearchMode(query);

  if (!normalized) {
    return "";
  }

  return naturalLanguage ? `? ${normalized}` : normalized;
}

function isRecentSearchEntry(value: unknown): value is RecentSearchEntry {
  if (!value || typeof value !== "object") {
    return false;
  }

  const candidate = value as { query?: unknown; filters?: unknown };

  return typeof candidate.query === "string" && candidate.filters != null && typeof candidate.filters === "object";
}

function loadRecentSearches(): RecentSearchEntry[] {
  try {
    const rawValue = getMailItem(SEARCH_HISTORY_STORAGE_KEY);
    if (!rawValue) {
      return [];
    }

    const parsed = JSON.parse(rawValue) as unknown;
    if (!Array.isArray(parsed)) {
      return [];
    }

    return parsed
      .filter(isRecentSearchEntry)
      .map((entry) => ({
        query: normalizeSearchQuery(entry.query),
        filters: sanitizeSearchFilters(entry.filters),
      }))
      .filter((entry) => entry.query.length > 0 || hasActiveSearchFilters(entry.filters))
      .slice(0, SEARCH_HISTORY_LIMIT);
  } catch {
    return [];
  }
}

function areRecentSearchesEqual(a: RecentSearchEntry, b: RecentSearchEntry) {
  return a.query === b.query && JSON.stringify(a.filters) === JSON.stringify(b.filters);
}

function buildRecentSearchEntry(query: string, filters: SearchFilters): RecentSearchEntry {
  return {
    query: normalizeSearchQuery(query),
    filters: sanitizeSearchFilters(filters),
  };
}

function formatFilterSummary(filters: SearchFilters) {
  const parts: string[] = [];

  if (filters.from) {
    parts.push(i18n.t("search.filterFrom", { value: filters.from }));
  }
  if (filters.to) {
    parts.push(i18n.t("search.filterTo", { value: filters.to }));
  }
  if (filters.hasAttachment) {
    parts.push(i18n.t("search.filterAttachment"));
  }
  if (filters.isUnread) {
    parts.push(i18n.t("search.filterUnread"));
  }
  if (filters.isStarred) {
    parts.push(i18n.t("search.filterStarred"));
  }
  if (filters.dateFrom) {
    parts.push(i18n.t("search.filterAfter", { value: filters.dateFrom }));
  }
  if (filters.dateTo) {
    parts.push(i18n.t("search.filterBefore", { value: filters.dateTo }));
  }

  return parts;
}

function formatRecentSearchLabel(entry: RecentSearchEntry) {
  const filterSummary = formatFilterSummary(entry.filters);

  if (entry.query && filterSummary.length > 0) {
    return `${entry.query} • ${filterSummary.join(" • ")}`;
  }

  if (entry.query) {
    return entry.query;
  }

  return filterSummary.join(" • ");
}

function getRelativeDateIso(daysAgo: number) {
  const date = new Date();
  date.setHours(0, 0, 0, 0);
  date.setDate(date.getDate() - daysAgo);
  return date.toISOString().slice(0, 10);
}

const SEARCH_OPERATORS = [
  { prefix: "from:", example: "from:user@example.com" },
  { prefix: "to:", example: "to:user@example.com" },
  { prefix: "has:", example: "has:attachment" },
  { prefix: "is:", example: "is:unread" },
  { prefix: "before:", example: "before:2024-01-01" },
  { prefix: "after:", example: "after:2024-01-01" },
  { prefix: "subject:", example: "subject:meeting" },
  { prefix: "in:", example: "in:inbox" },
] as const;

function detectActiveOperators(query: string): string[] {
  return SEARCH_OPERATORS
    .filter((op) => query.toLowerCase().includes(op.prefix))
    .map((op) => op.prefix.slice(0, -1));
}

const SEARCH_TIPS: SearchTip[] = [
  {
    id: "from",
    get label() { return i18n.t("search.tips.from.label"); },
    get description() { return i18n.t("search.tips.from.description"); },
    filters: { from: "alice@example.com" },
  },
  {
    id: "to",
    get label() { return i18n.t("search.tips.to.label"); },
    get description() { return i18n.t("search.tips.to.description"); },
    filters: { to: "team@example.com" },
  },
  {
    id: "attachment",
    get label() { return i18n.t("search.tips.attachment.label"); },
    get description() { return i18n.t("search.tips.attachment.description"); },
    filters: { hasAttachment: true },
  },
  {
    id: "unread",
    get label() { return i18n.t("search.tips.unread.label"); },
    get description() { return i18n.t("search.tips.unread.description"); },
    filters: { isUnread: true },
  },
  {
    id: "phrase",
    get label() { return i18n.t("search.tips.phrase.label"); },
    get description() { return i18n.t("search.tips.phrase.description"); },
    query: '"quarterly review"',
  },
  {
    id: "date",
    get label() { return i18n.t("search.tips.date.label"); },
    get description() { return i18n.t("search.tips.date.description"); },
    filters: { dateFrom: getRelativeDateIso(7) },
  },
];

interface EmailListProps {
  archiveFolders?: {id: string; account_id: string}[];
  /** Each account's Spam folder; blocking a sender files its mail there. */
  spamFolders?: {id: string; account_id: string; name: string}[];
  onEmailsRemoved?: (ids: string[]) => void;
  /**
   * Archive / move to Trash for one row, with Undo. The app owns the undo window and its list
   * state; `restoreInList` puts the row back into this list's search results on Undo or failure.
   * Without them the list acts at once itself.
   */
  onArchiveEmail?: (email: EmailSummary, restoreInList: () => void) => void;
  onDeleteEmail?: (email: EmailSummary, restoreInList: () => void) => void;
  /** The selection's Delete, with Undo like `onDeleteEmail`. */
  onDeleteEmails?: (emails: EmailSummary[], restoreInList: () => void) => void;
  /**
   * Moves several emails to one folder with the app's Undo toast (selection Archive, Smart Inbox
   * "Archive all in section"). Without it the list moves them at once itself.
   */
  /**
   * Moves with one Undo. `target` is a folder id, or target folder id -> email ids when the emails
   * go to different folders (each account's Archive); `onRestore` puts them back in search results.
   */
  onMoveEmailsWithUndo?: (
    emails: EmailSummary[],
    target: string | ReadonlyMap<string, readonly string[]>,
    successMessage: string,
    onRestore?: () => void,
  ) => void;
  /** Applies server-confirmed read/star changes to the parent's list state. */
  onEmailsUpdated?: (ids: string[], patch: EmailStatePatch) => void;
  /** IDs of emails pinned on the server; seeds the row pin state. */
  pinnedIds?: ReadonlySet<string>;
  searchRequest?: {query: string} | null;
  emails: EmailSummary[];
  selectedEmailId: string | null;
  onSelectEmail: (id: string) => void;
  onToggleStar: (id: string) => void;
  loading: boolean;
  accountId?: string;
  folderId?: string;
  archiveFolderId?: string;
  onLoadMore?: () => void;
  hasMore?: boolean;
  onPin?: (id: string, nextPinned: boolean) => void | Promise<void>;
  onSnooze?: (id: string) => void;
  onReply?: (id: string) => void;
  onForward?: (id: string) => void;
  smartCategory?: SmartCategory | null;
  onSmartCategoryChange?: (category: SmartCategory) => void;
  density?: 'comfortable' | 'compact';
  mailboxTitle?: string;
  onCompose?: () => void;
  onSync?: () => void | Promise<void>;
  composeDisabled?: boolean;
  syncBusy?: boolean;
  syncError?: string | null;
  /** Told whether the list currently shows `syncError` in its own card, so the app reports it once. */
  onSyncErrorShownChange?: (shown: boolean) => void;
  enqueueRetry?: EnqueueRetry;
  /** The connected accounts when this list mixes them (unified views); each row is marked. */
  mixedAccounts?: readonly AccountSummary[];
  /** True when rendering Inbox (single or unified) — enables Gatekeeper banner & Smart/Classic toggle. */
  isInboxView?: boolean;
  /** Called after Gatekeeper approves/blocks a sender or inline state requires refreshing the list. */
  onRefreshList?: () => void;
  /** Called when batch Snooze is clicked from the selection bar. */
  onBatchSnooze?: (emailIds: string[]) => void;
  /** Keyboard `x` toggle-select request from the parent shell. */
  toggleSelectRequest?: { emailId: string; seq: number } | null;
}

interface EmailRowProps {
  email: EmailSummary;
  isPinned: boolean;
  selectedEmailId: string | null;
  selectedIds: Set<string>;
  batchMode: boolean;
  isMobile: boolean;
  highlightQuery?: string;
  onSelectEmail: (id: string) => void;
  onToggleStar: (id: string) => void;
  archiveFolderId?: string;
  folderId?: string;
  onPin?: (id: string, nextPinned: boolean) => void | Promise<void>;
  onSnooze?: (id: string) => void;
  onUnsnooze?: (id: string) => void;
  onClearReminder?: (id: string) => void;
  onReply?: (id: string) => void;
  onForward?: (id: string) => void;
  onBlockSender?: (id: string) => void;
  onArchive: (id: string) => void;
  onDelete: (id: string) => void;
  onToggleRead: (email: EmailSummary) => void;
  toggleSelection: (id: string) => void;
  enterSelectionMode: (id: string) => void;
  density?: 'comfortable' | 'compact';
  /** Set in a view that mixes accounts: the row shows which account the mail is in. */
  account?: { color: string; label: string };
  /** A phone row opens its action menu from a button instead of a right-click. */
  onOpenMenu?: (at: { x: number; y: number }) => void;
  /** The list's one Tab stop (roving tabindex); every other row is reached with the arrow keys. */
  isTabStop?: boolean;
  /** Arrow/Home/End/PageUp/PageDown on a row: the list moves focus to the row the key names. */
  onRowNavigate?: (emailId: string, key: RowNavigationKey) => void;
  onRowFocus?: (emailId: string) => void;
}

export type RowNavigationKey = "ArrowDown" | "ArrowUp" | "Home" | "End" | "PageDown" | "PageUp";
const ROW_NAVIGATION_KEYS = new Set<string>(["ArrowDown", "ArrowUp", "Home", "End", "PageDown", "PageUp"]);

/** The row index a navigation key moves to, clamped to the list. */
export function rowNavigationTarget(index: number, count: number, key: RowNavigationKey, page = 10): number {
  if (count <= 0) return -1;
  const next = key === "ArrowDown" ? index + 1
    : key === "ArrowUp" ? index - 1
      : key === "Home" ? 0
        : key === "End" ? count - 1
          : key === "PageDown" ? index + page
            : index - page;
  return Math.min(Math.max(next, 0), count - 1);
}

function handleRowKeyDown(
  event: React.KeyboardEvent<HTMLDivElement>,
  emailId: string,
  activate: (id: string) => void,
  navigate?: (id: string, key: RowNavigationKey) => void,
  openMenu?: (at: { x: number; y: number }) => void,
) {
  // Keys pressed on nested controls (checkbox, star, pin...) belong to them.
  if (event.target !== event.currentTarget) {
    return;
  }
  if (event.key === "Enter" || event.key === " ") {
    event.preventDefault();
    activate(emailId);
    return;
  }
  if (navigate && ROW_NAVIGATION_KEYS.has(event.key) && !event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
    event.preventDefault();
    navigate(emailId, event.key as RowNavigationKey);
    return;
  }
  // The menu key or Shift+F10 opens the row's actions beside the row, not at the window corner.
  if (openMenu && (event.key === "ContextMenu" || (event.key === "F10" && event.shiftKey))) {
    event.preventDefault();
    const rect = event.currentTarget.getBoundingClientRect();
    openMenu({ x: rect.left + Math.min(48, rect.width / 2), y: rect.top + Math.min(rect.height, 32) });
  }
}

export function areEmailRowPropsEqual(prevProps: EmailRowProps, nextProps: EmailRowProps): boolean {
  const wasSelected = prevProps.selectedIds.has(prevProps.email.id);
  const isSelected = nextProps.selectedIds.has(nextProps.email.id);
  const wasActive = prevProps.selectedEmailId === prevProps.email.id;
  const isActive = nextProps.selectedEmailId === nextProps.email.id;

  return (
    prevProps.email === nextProps.email &&
    prevProps.isPinned === nextProps.isPinned &&
    prevProps.highlightQuery === nextProps.highlightQuery &&
    wasSelected === isSelected &&
    wasActive === isActive &&
    prevProps.batchMode === nextProps.batchMode &&
    prevProps.isMobile === nextProps.isMobile &&
    prevProps.density === nextProps.density &&
    prevProps.onSelectEmail === nextProps.onSelectEmail &&
    prevProps.onToggleStar === nextProps.onToggleStar &&
    prevProps.archiveFolderId === nextProps.archiveFolderId &&
    prevProps.folderId === nextProps.folderId &&
    prevProps.onPin === nextProps.onPin &&
    prevProps.onSnooze === nextProps.onSnooze &&
    prevProps.onUnsnooze === nextProps.onUnsnooze &&
    prevProps.onClearReminder === nextProps.onClearReminder &&
    prevProps.onReply === nextProps.onReply &&
    prevProps.onForward === nextProps.onForward &&
    prevProps.onArchive === nextProps.onArchive &&
    prevProps.onDelete === nextProps.onDelete &&
    prevProps.onToggleRead === nextProps.onToggleRead &&
    prevProps.toggleSelection === nextProps.toggleSelection &&
    prevProps.isTabStop === nextProps.isTabStop &&
    prevProps.onRowNavigate === nextProps.onRowNavigate &&
    prevProps.onRowFocus === nextProps.onRowFocus &&
    prevProps.account?.label === nextProps.account?.label &&
    prevProps.account?.color === nextProps.account?.color
  );
}

export const EmailRow = React.memo(function EmailRow({
  email,
  isPinned,
  selectedEmailId,
  selectedIds,
  batchMode,
  isMobile,
  highlightQuery,
  onSelectEmail,
  onToggleStar,
  archiveFolderId,
  folderId,
  onPin,
  onSnooze,
  onUnsnooze,
  onClearReminder,
  onReply,
  onForward,
  onBlockSender,
  onArchive,
  onDelete,
  onToggleRead,
  toggleSelection,
  enterSelectionMode,
  density = 'comfortable',
  account,
  isTabStop = false,
  onRowNavigate,
  onRowFocus,
}: EmailRowProps) {
  const [menuAt, setMenuAt] = useState<{ x: number; y: number } | null>(null);
  const onOpenMenu = isMobile ? setMenuAt : undefined;
  const handleMenuOpenChange = useCallback((open: boolean) => {
    if (!open) setMenuAt(null);
  }, []);
  const { t } = useTranslation();
  const isSelected = selectedIds.has(email.id);
  const senderText = email.from_name ?? email.from_address;
  const formattedDate = formatRelativeDate(email.date);
  const actionButtonClassName = cn(
    "mail-pressable flex items-center justify-center rounded-md text-muted-foreground transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary",
    isMobile ? "h-11 w-11" : "h-7 w-7",
  );
  const rowSpacingClassName = isMobile
    ? "min-h-[88px] gap-2.5 pr-4 py-4"
    : density === "compact"
      ? "gap-0 pr-3 py-1.5"
      : "gap-0 pr-3 py-3";
  const rowInteractionHandlers = useLongPress({
    onLongPress: () => {
      if (!isMobile || batchMode) {
        return;
      }

      enterSelectionMode(email.id);
    },
    disabled: !isMobile,
  });

  return (
    <DraggableEmail emailId={email.id}>
      <ContextMenu
        email={email}
        onReply={onReply}
        onForward={onForward}
        onBlockSender={onBlockSender}
        openAt={menuAt}
        onOpenChange={handleMenuOpenChange}
        onToggleStar={onToggleStar}
        onPin={onPin}
        isPinned={isPinned}
        onSnooze={onSnooze}
        onArchive={archiveFolderId ? (id) => void onArchive(id) : undefined}
        onDelete={(id) => void onDelete(id)}
        onMarkRead={email.is_read ? undefined : () => void onToggleRead(email)}
        onMarkUnread={email.is_read ? () => void onToggleRead(email) : undefined}
      >
        <SwipeableRow
          onSwipeLeft={archiveFolderId ? () => void onArchive(email.id) : () => void onDelete(email.id)}
          onSwipeRight={() => void onToggleRead(email)}
          leftLabel={archiveFolderId ? t("email.row.archive") : t("email.row.delete")}
          leftIcon={archiveFolderId ? "archive" : "delete"}
          rightLabel={email.is_read ? t("email.row.markUnread") : t("email.row.markRead")}
          rightIcon={email.is_read ? "unread" : "read"}
          disabled={batchMode || !isMobile}
        >
          <div
            role="row"
            // Roving tabindex: the list is one Tab stop; arrow keys move between rows and the
            // row's actions are its keys, its menu (menu key / Shift+F10) and the More button.
            tabIndex={isTabStop ? 0 : -1}
            data-email-row-id={email.id}
            aria-selected={selectedEmailId === email.id}
            aria-label={[
              email.is_read ? null : t("email.row.unread"),
              senderText,
              account?.label ?? null,
              email.subject,
              formattedDate,
              email.is_starred ? t("email.row.starred") : null,
              isPinned ? t("email.row.pinned") : null,
              email.has_attachments ? t("email.row.hasAttachment") : null,
              email.is_draft ? t("email.row.draft") : null,
              batchMode && isSelected ? t("email.row.checked") : null,
            ].filter(Boolean).join(", ")}
            onFocus={(event) => { if (event.target === event.currentTarget) onRowFocus?.(email.id); }}
            onClick={() => (batchMode ? toggleSelection(email.id) : onSelectEmail(email.id))}
            onKeyDown={(event) => handleRowKeyDown(event, email.id, batchMode ? toggleSelection : onSelectEmail, onRowNavigate, setMenuAt)}
            {...rowInteractionHandlers}
            className={`mail-row group relative flex w-full cursor-default items-start border-b border-border/40 pl-3 text-left ${rowSpacingClassName} ${
              isSelected || selectedEmailId === email.id
                ? "bg-primary/10"
                : "hover:bg-surface-hover"
            }`}
          >
            <div role="gridcell" className={cn("flex min-w-0 flex-1 items-start", isMobile ? "gap-2.5" : "gap-0")}>
            <div className={cn("relative shrink-0", isMobile ? "mt-0 flex h-11 w-11 items-center justify-center" : "mt-0.5 h-8 w-8")}>
              <Avatar
                name={email.from_name || email.from_address}
                email={email.from_address}
                size={isMobile ? "md" : "sm"}
                className={cn(
                  "transition-opacity",
                  batchMode || isSelected
                    ? "opacity-0"
                    : !isMobile && "group-hover:opacity-0 group-focus-within:opacity-0",
                )}
              />
              <button
                type="button"
                role="checkbox"
                tabIndex={-1}
                aria-checked={isSelected}
                aria-label={t("email.selectEmailFrom", { sender: senderText })}
                onClick={(e) => {
                  e.stopPropagation();
                  toggleSelection(email.id);
                }}
                className={cn(
                  "absolute inset-0 flex items-center justify-center rounded-full transition-opacity focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary",
                  batchMode || isSelected
                    ? "opacity-100"
                    : isMobile
                      ? "pointer-events-none opacity-0"
                      : "opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 focus-visible:opacity-100",
                  "text-muted-foreground hover:text-foreground",
                )}
              >
                {isSelected ? <CheckSquare size={isMobile ? 18 : 16} className="text-primary" /> : <Square size={isMobile ? 18 : 16} />}
              </button>
              {!email.is_read && !batchMode && !isSelected && (
                // Sits on the avatar's corner, inside the row, instead of floating at the pane edge.
                <span
                  aria-hidden="true"
                  data-unread-dot
                  className={cn(
                    "pointer-events-none absolute h-2.5 w-2.5 rounded-full bg-primary ring-2 ring-card",
                    isMobile ? "left-0.5 top-0.5" : "-left-0.5 -top-0.5",
                  )}
                />
              )}
            </div>
             <div className={cn("min-w-0 flex-1", isMobile ? "pt-0.5" : "ml-2.5")}>
               <div className={cn("flex gap-2", isMobile ? "items-center" : "items-start")}>
                 <div className="min-w-0 flex-1">
                   <div className="flex items-center gap-2">
                    <span
                      className={`min-w-0 truncate text-sm ${
                        email.is_read
                          ? "font-medium text-muted-foreground"
                          : "font-semibold text-foreground"
                      }`}
                    >
                      {highlightText(senderText, highlightQuery ?? "")}
                    </span>
                    {account && (
                      <span
                        data-account-label
                        className="flex shrink-0 items-center gap-1 text-xs text-muted-foreground"
                      >
                        <span aria-hidden="true" className="size-2 shrink-0 rounded-full" style={{ backgroundColor: account.color }} />
                        {/* The sender gives way first; the account keeps a readable width. */}
                        <span className="max-w-[7rem] truncate">{account.label}</span>
                      </span>
                    )}
                    {isPinned && (
                      <Pin size={13} className="shrink-0 fill-primary text-primary" aria-label={t("email.row.pinned")} />
                    )}
                    {email.is_starred && (
                      <Star size={13} className="shrink-0 fill-amber-400 text-amber-400" aria-label={t("email.row.starred")} />
                    )}
                    {email.is_draft && (
                      <span className={cn("shrink-0 rounded-sm bg-status-warning-container px-1 font-semibold uppercase tracking-wide text-status-warning-on", isMobile ? "text-xs" : "text-[10px]")}>
                        {t("email.row.draft")}
                      </span>
                    )}
                    {archiveFolderId && email.folder_id === archiveFolderId && folderId !== archiveFolderId && (
                      <Archive size={13} className="shrink-0 text-muted-foreground" aria-label={t("email.row.archived")} />
                    )}
                    {email.has_attachments && (
                      <Paperclip size={13} className="shrink-0 text-muted-foreground" role="img" aria-label={t("email.row.hasAttachment")} />
                    )}
                  </div>
                </div>
                <div className={cn("ml-1 shrink-0 text-xs text-muted-foreground", isMobile ? "flex min-h-11 items-start" : "flex h-6 items-start")}>
                  <div className={cn("relative items-start justify-end", isMobile ? "flex min-h-11" : "flex h-6")}>
                    {isMobile && (
                      <div>
                        <button
                          type="button"
                          tabIndex={-1}
                          aria-label={t("email.row.moreActions")}
                          aria-haspopup="menu"
                          title={t("email.row.moreActions")}
                          className={actionButtonClassName}
                          onClick={(event) => {
                            event.stopPropagation();
                            const r = event.currentTarget.getBoundingClientRect();
                            onOpenMenu?.({ x: Math.max(8, r.right - 180), y: r.bottom + 4 });
                          }}
                        >
                          <MoreHorizontal size={18} />
                        </button>
                      </div>
                    )}
                    <div className={cn(
                      "mail-row-actions absolute right-0 items-start justify-end",
                      isMobile ? "hidden" : "flex",
                      isMobile ? "inset-y-0 opacity-100" : "-top-1 pointer-events-none opacity-0 group-hover:pointer-events-auto group-hover:opacity-100 group-focus-within:pointer-events-auto group-focus-within:opacity-100",
                    )}>
                      <div className={cn(
                        "flex max-w-[14rem] justify-end rounded-lg bg-popover/95 p-0.5 shadow-md ring-1 ring-border/60 backdrop-blur-md",
                        isMobile ? "pointer-events-auto gap-2 flex-wrap" : "pointer-events-auto gap-1 flex-nowrap",
                      )}>
                    <button
                      type="button"
                      tabIndex={-1}
                      onClick={(e) => {
                        e.stopPropagation();
                        void onToggleStar(email.id);
                      }}
                       className={cn(actionButtonClassName, "hover:bg-surface-hover hover:text-foreground")}
                      aria-label={email.is_starred ? t("email.row.unstar") : t("email.row.star")}
                      title={email.is_starred ? t("email.row.unstar") : t("email.row.star")}
                    >
                      <Star
                        size={14}
                        className={
                          email.is_starred
                            ? "fill-amber-400 text-amber-400"
                            : "text-muted-foreground"
                        }
                      />
                    </button>
                    {onPin && (
                      <button
                        type="button"
                        tabIndex={-1}
                        onClick={(e) => {
                          e.stopPropagation();
                          void onPin(email.id, !isPinned);
                        }}
                         className={cn(actionButtonClassName, `transition-colors ${
                           isPinned
                             ? "bg-primary/10 text-primary hover:bg-primary/15 hover:text-primary"
                             : "text-muted-foreground hover:bg-surface-hover hover:text-foreground"
                         }`)}
                        aria-label={isPinned ? t("email.row.unpin") : t("email.row.pin")}
                        title={isPinned ? t("email.row.unpin") : t("email.row.pin")}
                      >
                        <Pin size={14} className={isPinned ? "fill-primary text-primary" : undefined} />
                      </button>
                    )}
                    {onSnooze && (
                      <button
                        type="button"
                        tabIndex={-1}
                        onClick={(e) => {
                          e.stopPropagation();
                          onSnooze(email.id);
                        }}
                         className={cn(actionButtonClassName, "hover:bg-surface-hover hover:text-foreground")}
                        aria-label={t("email.row.snooze")}
                        title={t("email.row.snooze")}
                      >
                        <Clock size={14} />
                      </button>
                    )}
                    {archiveFolderId && (
                      <button
                        type="button"
                        tabIndex={-1}
                        onClick={(e) => {
                          e.stopPropagation();
                          void onArchive(email.id);
                        }}
                         className={cn(actionButtonClassName, "hover:bg-surface-hover hover:text-foreground")}
                        aria-label={t("app.archive")}
                        title={t("app.archive")}
                      >
                        <Archive size={14} />
                      </button>
                    )}
                    <button
                      type="button"
                      tabIndex={-1}
                      onClick={(e) => {
                        e.stopPropagation();
                        void onToggleRead(email);
                      }}
                       className={cn(actionButtonClassName, "hover:bg-surface-hover hover:text-foreground")}
                      aria-label={email.is_read ? t("email.row.markUnread") : t("email.row.markRead")}
                      title={email.is_read ? t("email.row.markUnread") : t("email.row.markRead")}
                    >
                      {email.is_read ? <MailOpen size={14} /> : <Mail size={14} />}
                    </button>
                    <button
                      type="button"
                      tabIndex={-1}
                      onClick={(e) => {
                        e.stopPropagation();
                        void onDelete(email.id);
                      }}
                       className={cn(actionButtonClassName, "hover:bg-destructive/10 hover:text-destructive")}
                      aria-label={t("email.row.delete")}
                      title={t("email.row.delete")}
                    >
                      <Trash2 size={14} />
                    </button>
                    {!isMobile && (
                      // Every row action in one menu, for pointer users who do not right-click.
                      <button
                        type="button"
                        tabIndex={-1}
                        aria-label={t("email.row.moreActions")}
                        aria-haspopup="menu"
                        title={t("email.row.moreActions")}
                        className={cn(actionButtonClassName, "hover:bg-surface-hover hover:text-foreground")}
                        onClick={(event) => {
                          event.stopPropagation();
                          const r = event.currentTarget.getBoundingClientRect();
                          setMenuAt({ x: Math.max(8, r.right - 180), y: r.bottom + 4 });
                        }}
                      >
                        <MoreHorizontal size={14} />
                      </button>
                    )}
                      </div>
                    </div>
                    <span className={cn(
                      "whitespace-nowrap text-right leading-4 tabular-nums",
                      // A phone keeps the time on the sender line, left of the More button.
                      isMobile ? "order-first self-center pr-1" : "mail-row-date pt-0.5 group-hover:opacity-0 group-focus-within:opacity-0",
                    )}>
                      {formattedDate}
                    </span>
                  </div>
                </div>
              </div>
               <span
                 className={`mt-0.5 block truncate text-sm ${
                   email.is_read ? "text-muted-foreground" : "font-medium text-foreground"
                }`}
              >
                {highlightText(email.subject, highlightQuery ?? "")}
              </span>
              <span className="mt-0.5 block truncate text-xs text-muted-foreground">
                {highlightText(email.snippet, highlightQuery ?? "")}
              </span>
              {(email.snoozed_until || email.reminder_at) && (
                <div className={cn("mt-1.5 flex flex-wrap items-center gap-1.5", isMobile ? "text-xs" : "text-[11px]")}>
                  {email.snoozed_until && (
                    <span className="inline-flex items-center gap-1 rounded-md bg-secondary px-1.5 py-0.5 text-foreground">
                      <Clock size={11} className="shrink-0 text-primary" aria-hidden="true" />
                      <span>{t("email.snoozedUntil", { time: formatRelativeDate(email.snoozed_until) })}</span>
                      {onUnsnooze && (
                        <button
                          type="button"
                          tabIndex={-1}
                          onClick={(e) => {
                            e.stopPropagation();
                            onUnsnooze(email.id);
                          }}
                          className="ml-0.5 rounded px-1 font-medium text-primary hover:bg-background/60"
                        >
                          {t("email.unsnooze")}
                        </button>
                      )}
                    </span>
                  )}
                  {email.reminder_at && (
                    <span className="inline-flex items-center gap-1 rounded-md bg-secondary px-1.5 py-0.5 text-foreground">
                      <BellRing size={11} className="shrink-0 text-primary" aria-hidden="true" />
                      <span>{t("email.reminderDue", { time: formatRelativeDate(email.reminder_at) })}</span>
                      {onClearReminder && (
                        <button
                          type="button"
                          tabIndex={-1}
                          onClick={(e) => {
                            e.stopPropagation();
                            onClearReminder(email.id);
                          }}
                          className="ml-0.5 rounded px-1 font-medium text-primary hover:bg-background/60"
                        >
                          {t("email.clearReminder")}
                        </button>
                      )}
                    </span>
                  )}
                </div>
              )}
            </div>
            </div>
          </div>
        </SwipeableRow>
      </ContextMenu>
    </DraggableEmail>
  );
}, areEmailRowPropsEqual);

export function EmailList({
  archiveFolders,
  spamFolders: _spamFolders,
  onEmailsRemoved,
  onArchiveEmail,
  onDeleteEmail,
  onDeleteEmails,
  onMoveEmailsWithUndo,
  onEmailsUpdated,
  pinnedIds,
  searchRequest,
  emails,
  selectedEmailId,
  onSelectEmail,
  onToggleStar,
  loading,
  accountId,
  folderId,
  archiveFolderId,
  onLoadMore,
  hasMore,
  onPin,
  onSnooze,
  onReply,
  onForward,
  smartCategory,
  onSmartCategoryChange,
  density = 'comfortable',
  mailboxTitle,
  onCompose,
  onSync,
  composeDisabled,
  syncBusy,
  syncError,
  onSyncErrorShownChange,
  enqueueRetry,
  mixedAccounts,
  isInboxView = false,
  onRefreshList,
  onBatchSnooze,
  toggleSelectRequest,
}: EmailListProps) {
  const { toast } = useToast();
  const accountDisplay = useAccountDisplay();
  const rowAccounts = useMemo(() => {
    if (!mixedAccounts || mixedAccounts.length < 2) return null;
    const ids = mixedAccounts.map((account) => account.id);
    return new Map(mixedAccounts.map((account) => {
      const shown = displayFor(account.id, ids, accountDisplay);
      return [account.id, { color: shown.color, label: shown.alias ?? account.email.split("@")[0] ?? account.email }];
    }));
  }, [mixedAccounts, accountDisplay]);
  const confirm = useConfirm();
  const { t } = useTranslation();
  const isMobile = useIsMobile();
  const mailboxLabel = mailboxTitle ?? t("sidebar.inbox");
  // Secondary text stays legible on a phone (12px floor).
  const smallText = isMobile ? "text-xs" : "text-[11px]";
  // No Trash folder on the account: the delete would be permanent, so ask first (B10).
  const confirmNoTrashDelete = useCallback(
    (count: number) =>
      confirm({
        title: t("app.deleteEmailTitle"),
        message: t("app.noTrashDeleteConfirm", { count }),
        confirmLabel: t("app.deletePermanently"),
        danger: true,
      }),
    [confirm, t],
  );
  const { keyboardVisible, keyboardHeight } = useVirtualKeyboard();
  const [searchQuery, setSearchQuery] = useState("");
  const [searchScope, setSearchScope] = useState<SearchScope>("current");
  const [searchResults, setSearchResults] = useState<SearchResult | null>(null);
  const [searchLoading, setSearchLoading] = useState(false);
  const [remoteSearchLoading, setRemoteSearchLoading] = useState(false);
  const capabilities = useAccountCapabilities(accountId ? [accountId] : []);
  const serverSearchSupported = !accountId || capabilities[accountId]?.search !== false;
  const [inboxMode, setInboxMode] = useState<"classic" | "smart">(() => {
    const saved = getMailItem(MAIL_INBOX_MODE_STORAGE_KEY);
    return saved === "smart" ? "smart" : "classic";
  });
  const handleInboxModeChange = useCallback((mode: "classic" | "smart") => {
    setInboxMode(mode);
    setMailItem(MAIL_INBOX_MODE_STORAGE_KEY, mode);
  }, []);
  const [isSearchFocused, setIsSearchFocused] = useState(false);
  const [recentSearches, setRecentSearches] = useState<RecentSearchEntry[]>(() => loadRecentSearches());
  const debounceRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const searchContainerRef = useRef<HTMLDivElement>(null);
  const parentRef = useRef<HTMLDivElement>(null);
  const sentinelRef = useRef<HTMLDivElement>(null);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [optimisticPinnedIds, setOptimisticPinnedIds] = useState<Set<string>>(() => new Set(pinnedIds ?? []));
  useEffect(() => {
    setOptimisticPinnedIds(new Set(pinnedIds ?? []));
  }, [pinnedIds]);
  const [isSelectionMode, setIsSelectionMode] = useState(false);
  const batchMode = isMobile ? isSelectionMode : selectedIds.size > 0;
  const [searchFilters, setSearchFilters] = useState<SearchFilters>({});
  const scopeOptions = useMemo(() => getSearchScopeOptions(mailboxLabel, accountId, folderId), [mailboxLabel, accountId, folderId]);
  const effectiveSearchScope = scopeOptions.some((option) => option.value === searchScope)
    ? searchScope
    : scopeOptions[0]?.value ?? "current";
  const displayEmails = searchResults?.emails ?? emails;
  const emailById = useMemo(() => new Map(displayEmails.map((email) => [email.id, email])), [displayEmails]);
  const { naturalLanguage, normalized } = useMemo(() => getSearchMode(searchQuery), [searchQuery]);
  const sanitizedSearchFilters = useMemo(() => sanitizeSearchFilters(searchFilters), [searchFilters]);
  const hasFilters = Object.keys(sanitizedSearchFilters).length > 0;
  const isSearchActive = (normalized.length > 0 || naturalLanguage || hasFilters) && searchResults !== null;
  const highlightQuery = !naturalLanguage && searchResults ? normalized : "";
  const searchScopeLabel = scopeOptions.find((option) => option.value === effectiveSearchScope)?.label ?? mailboxLabel;
  const shouldShowIdlePanel = isSearchFocused && !searchLoading && normalized.length === 0 && !hasFilters && searchResults === null;
  const showsSyncErrorCard = !!syncError && !(loading && emails.length === 0) && !shouldShowIdlePanel && displayEmails.length === 0;
  useEffect(() => {
    onSyncErrorShownChange?.(showsSyncErrorCard);
  }, [onSyncErrorShownChange, showsSyncErrorCard]);
  useEffect(() => () => onSyncErrorShownChange?.(false), [onSyncErrorShownChange]);
  const activeOperators = useMemo(() => detectActiveOperators(searchQuery), [searchQuery]);

  const [showSaveSearch, setShowSaveSearch] = useState(false);
  const [saveSearchName, setSaveSearchName] = useState("");
  const saveSearchInputRef = useRef<HTMLInputElement>(null);
  const [showAutocomplete, setShowAutocomplete] = useState(false);

  // Pull-to-refresh fetches new mail; pagination (onLoadMore) is for the
  // bottom of the list and must not run here.
  const refreshEmails = useCallback(async () => {
    if (onSync) {
      await onSync();
      return;
    }

    if (accountId && folderId) {
      await api.syncFolder(accountId, folderId);
      return;
    }

    if (accountId) {
      await api.syncFolders(accountId);
    }
  }, [accountId, folderId, onSync]);

  const {
    bindings: pullToRefreshBindings,
    isPulling,
    isRefreshing,
    pullDistance,
    progress: pullProgress,
  } = usePullToRefresh({
    onRefresh: refreshEmails,
    disabled: !isMobile || searchLoading || loading,
  });

  const autocompleteRecentSearches = useMemo(
    () => recentSearches.map((e) => e.query).filter(Boolean),
    [recentSearches],
  );

  useEffect(() => {
    if (showSaveSearch && saveSearchInputRef.current) {
      saveSearchInputRef.current.focus();
    }
  }, [showSaveSearch]);

  const handleSaveSearch = useCallback(async () => {
    const name = saveSearchName.trim();
    if (!name) return;

    try {
      const scope = resolveSearchScope(effectiveSearchScope, accountId, folderId);
      await api.saveSearch(name, buildSavedSearchQuery(searchQuery, sanitizedSearchFilters), scope.accountId);
      toast("success", t("search.searchSaved"));
      setShowSaveSearch(false);
      setSaveSearchName("");
      window.dispatchEvent(new CustomEvent("maho-saved-searches-changed"));
    } catch (err) {
      toast("error", errorToastMessage(err, t("search.saveFailed")));
    }
  }, [saveSearchName, searchQuery, sanitizedSearchFilters, effectiveSearchScope, accountId, folderId, toast, t]);

  const persistRecentSearch = useCallback((query: string, filters: SearchFilters) => {
    const entry = buildRecentSearchEntry(query, filters);

    if (!entry.query && !hasActiveSearchFilters(entry.filters)) {
      return;
    }

    setRecentSearches((prev) => {
      const next = [entry, ...prev.filter((item) => !areRecentSearchesEqual(item, entry))].slice(0, SEARCH_HISTORY_LIMIT);
      localStorage.setItem(SEARCH_HISTORY_STORAGE_KEY, JSON.stringify(next));
      return next;
    });
  }, []);

  const applySearchState = useCallback((query: string, filters: SearchFilters) => {
    setSearchQuery(query);
    setSearchFilters(sanitizeSearchFilters(filters));
    setIsSearchFocused(true);
  }, []);

  const handleRecentSearchSelect = useCallback((entry: RecentSearchEntry) => {
    applySearchState(entry.query, entry.filters);
  }, [applySearchState]);

  const handleSearchTipSelect = useCallback((tip: SearchTip) => {
    applySearchState(tip.query ?? "", tip.filters ?? {});
  }, [applySearchState]);

  const searchGeneration = useRef(0);
  useEffect(() => {
    searchGeneration.current += 1;
    return () => { searchGeneration.current += 1; };
  }, [searchQuery, effectiveSearchScope, searchFilters, accountId, folderId, searchRequest]);
  // While a refined query or filter is debounced, the previous results stay up (with the spinner)
  // instead of the unfiltered folder flashing in; another mailbox's results never carry over.
  useEffect(() => {
    setSearchResults(null);
  }, [accountId, folderId]);

  async function runSearch(query: string, offset = 0) {
    const generation = ++searchGeneration.current;
    const { naturalLanguage, normalized } = getSearchMode(query);
    if (normalized.length === 0 && !hasFilters) {
      setSearchResults(null);
      setSearchLoading(false);
      return;
    }

    const scope = resolveSearchScope(effectiveSearchScope, accountId, folderId);
    setSearchLoading(true);

    try {
      const result = naturalLanguage
        ? await api.naturalLanguageSearch({
            query: normalized,
            account_id: scope.accountId,
            folder_id: scope.folderId,
          })
        : await api.searchEmails({
          query: normalized,
          account_id: scope.accountId,
          folder_id: scope.folderId,
          limit: 50,
          offset,
          from: sanitizedSearchFilters.from,
          to: sanitizedSearchFilters.to,
          has_attachment: sanitizedSearchFilters.hasAttachment || undefined,
          is_unread: sanitizedSearchFilters.isUnread || undefined,
          is_starred: sanitizedSearchFilters.isStarred || undefined,
          date_from: sanitizedSearchFilters.dateFrom || undefined,
          date_to: sanitizedSearchFilters.dateTo || undefined,
          });
      if (generation !== searchGeneration.current) return;
      setSearchResults(current => offset && current ? {...result, emails: [...current.emails, ...result.emails]} : result);
      persistRecentSearch(query, sanitizedSearchFilters);
    } catch (err) {
      if (generation !== searchGeneration.current) return;
      if (!offset) setSearchResults(null);
      toast(
        "error",
        errorToastMessage(err, t("search.searchFailed")),
      );
    } finally {
      if (generation === searchGeneration.current) setSearchLoading(false);
    }
  }

  const archiveFolderIdByAccount = useMemo(() => {
    const map = new Map<string, string>();
    if (archiveFolders) {
      for (const folder of archiveFolders) {
        if (!map.has(folder.account_id)) {
          map.set(folder.account_id, folder.id);
        }
      }
    }
    return map;
  }, [archiveFolders]);

  /**
   * Takes a batch of rows out of the current search results in one O(N) pass and one setState call,
   * returning a single O(N + K) restore function (no-op when no search is active).
   */
  const takeBatchFromSearchResults = useCallback((emailIds: readonly string[]) => {
    if (!searchResults || emailIds.length === 0) return NOOP_RESTORE;
    const idSet = new Set(emailIds);
    const removedRows: Array<{ index: number; email: EmailSummary }> = [];
    for (let i = 0; i < searchResults.emails.length; i++) {
      const email = searchResults.emails[i];
      if (idSet.has(email.id)) {
        removedRows.push({ index: i, email });
      }
    }
    if (removedRows.length === 0) return NOOP_RESTORE;
    const generation = searchGeneration.current;
    setSearchResults((current) => removeEmailsFromSearchResult(current, idSet));
    return () => {
      if (generation !== searchGeneration.current) return;
      setSearchResults((current) => restoreSearchResultRows(current, removedRows));
    };
  }, [searchResults]);

  /**
   * Takes a row out of the current search results and returns how to put it back (same place),
   * unless a newer search has replaced those results by then.
   */
  const takeFromSearchResults = useCallback(
    (emailId: string) => takeBatchFromSearchResults([emailId]),
    [takeBatchFromSearchResults],
  );

  const handleDelete = useCallback(async (emailId: string) => {
    const listed = emailById.get(emailId);
    if (onDeleteEmail && listed) {
      // Moving to Trash is undoable, so it does not ask; the app asks only for a permanent delete.
      onDeleteEmail(listed, takeFromSearchResults(emailId));
      return;
    }
    try {
      const ok = await confirm({
        title: t("email.list.deleteTitle"),
        message: t("email.list.deleteMessage"),
        confirmLabel: t("common.delete"),
        danger: true,
      });

      if (!ok) return;

      await deleteOrConfirmPermanent(api, [emailId], confirmNoTrashDelete);
      onEmailsRemoved?.([emailId]);
      void emitMailUpdated(emailId, "delete");
      setSearchResults((current) => removeEmailsFromSearchResult(current, [emailId]));
      toast("success", t("email.list.deleted"));
    } catch (err) {
      const retryAccountId = emailById.get(emailId)?.account_id ?? accountId;
      if (retryAccountId && enqueueRetry && isAuthRelatedError(err)) {
        enqueueRetry(retryAccountId, () => api.deleteEmail(emailId), t("app.delete"));
        return;
      }

      toast("error", errorToastMessage(err, t("email.list.deleteFailed")));
    }
  }, [accountId, confirm, confirmNoTrashDelete, emailById, enqueueRetry, t, toast, onEmailsRemoved, onDeleteEmail, takeFromSearchResults]);

  const handleArchive = useCallback(async (emailId: string) => {
    const listedAccountId = emailById.get(emailId)?.account_id;
    const targetFolderId = (listedAccountId ? archiveFolderIdByAccount.get(listedAccountId) : undefined) ?? archiveFolderId;
    if (!targetFolderId) return;
    const listed = emailById.get(emailId);
    if (onArchiveEmail && listed) {
      onArchiveEmail(listed, takeFromSearchResults(emailId));
      return;
    }

    try {
      await api.moveEmail(emailId, targetFolderId);
      onEmailsRemoved?.([emailId]);
      void emitMailUpdated(emailId, "move");
      setSearchResults((current) => removeEmailsFromSearchResult(current, [emailId]));
      toast("success", t("email.list.archived"));
    } catch (err) {
      console.error("[archive] moveEmail failed:", err, { emailId, archiveFolderId });
      const retryAccountId = emailById.get(emailId)?.account_id ?? accountId;
      if (retryAccountId && enqueueRetry && isAuthRelatedError(err)) {
        enqueueRetry(retryAccountId, () => api.moveEmail(emailId, targetFolderId), t("app.archive"));
        return;
      }

      toast("error", t("email.list.archiveFailed", { message: mailErrorMessage(err, t("email.list.updateFailed")) }));
    }
  }, [accountId, archiveFolderId, archiveFolderIdByAccount, emailById, enqueueRetry, t, toast, onEmailsRemoved, onArchiveEmail, takeFromSearchResults]);

  const handleBlockSender = useCallback(async (emailId: string) => {
    const email = emailById.get(emailId);
    if (!email) return;
    const sender = email.from_address.trim().toLowerCase();
    const ok = await confirm({
      title: t("email.list.blockTitle", { sender }),
      message: t("email.list.blockMessage"),
      confirmLabel: t("email.list.blockConfirm"),
      danger: true,
    });
    if (!ok) return;
    try {
      await api.blockSender(email.account_id, sender, true);
      const fromSender = emails.filter(
        (item) =>
          item.account_id === email.account_id &&
          item.from_address.trim().toLowerCase() === sender,
      );
      const moved = fromSender.map((item) => item.id);
      if (moved.length > 0) {
        onEmailsRemoved?.(moved);
        void emitMailUpdatedBatch(moved, "move");
        setSearchResults((current) => removeEmailsFromSearchResult(current, moved));
      }
      toast("success", t("email.list.blocked", { sender }));
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.list.blockFailed", { sender })));
    }
  }, [confirm, emailById, emails, onEmailsRemoved, t, toast]);

  const handleUnsnooze = useCallback(async (emailId: string) => {
    try {
      await api.unsnoozeEmail(emailId);
      onEmailsRemoved?.([emailId]);
      void emitMailUpdated(emailId, "move");
      toast("success", t("email.unsnoozed"));
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.list.updateFailed")));
    }
  }, [onEmailsRemoved, t, toast]);

  const handleClearReminder = useCallback(async (emailId: string) => {
    try {
      await api.clearReminder(emailId);
      onEmailsRemoved?.([emailId]);
      void emitMailUpdated(emailId, "move");
      toast("success", t("email.reminderCleared"));
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.list.updateFailed")));
    }
  }, [onEmailsRemoved, t, toast]);

  const handleSearchServer = useCallback(async () => {
    if (remoteSearchLoading || naturalLanguage) return;
    const scope = resolveSearchScope(effectiveSearchScope, accountId, folderId);
    setRemoteSearchLoading(true);
    try {
      const res = await api.searchEmailsRemote({
        query: normalized,
        account_id: scope.accountId,
        folder_id: scope.folderId,
        from: sanitizedSearchFilters.from,
        to: sanitizedSearchFilters.to,
        date_from: sanitizedSearchFilters.dateFrom,
        date_to: sanitizedSearchFilters.dateTo,
        is_unread: sanitizedSearchFilters.isUnread || undefined,
        is_starred: sanitizedSearchFilters.isStarred || undefined,
        limit: 50,
      });
      setSearchResults({
        emails: res.emails,
        total_count: res.total_count,
        query: res.query,
      });
      toast(
        "success",
        t("search.serverMatchesFound", {
          count: res.remote_matched,
          hydrated: res.hydrated_count,
        }),
      );
    } catch (err) {
      toast("error", errorToastMessage(err, t("search.serverSearchFailed")));
    } finally {
      setRemoteSearchLoading(false);
    }
  }, [
    accountId,
    effectiveSearchScope,
    folderId,
    naturalLanguage,
    normalized,
    remoteSearchLoading,
    sanitizedSearchFilters,
    t,
    toast,
  ]);

  const applyEmailPatch = useCallback((ids: string[], patch: EmailStatePatch, action: "markRead" | "markUnread" | "toggleStar") => {
    setSearchResults((current) => patchEmailsInSearchResult(current, ids, patch));
    onEmailsUpdated?.(ids, patch);
    void emitMailUpdatedBatch(ids, action);
  }, [onEmailsUpdated]);

  const handleToggleRead = useCallback(async (email: EmailSummary) => {
    try {
      if (email.is_read) {
        await api.markUnread(email.id);
      } else {
        await api.markRead(email.id);
      }
      applyEmailPatch([email.id], { is_read: !email.is_read }, email.is_read ? "markUnread" : "markRead");
      toast("success", email.is_read ? t("email.list.markedUnread") : t("email.list.markedRead"));
    } catch (err) {
      const retryLabel = email.is_read ? t("app.markUnread") : t("app.markRead");
      if (enqueueRetry && isAuthRelatedError(err)) {
        enqueueRetry(
          email.account_id,
          () => email.is_read ? api.markUnread(email.id) : api.markRead(email.id),
          retryLabel,
        );
        return;
      }

      toast("error", errorToastMessage(err, t("email.list.updateFailed")));
    }
  }, [applyEmailPatch, enqueueRetry, t, toast]);

  const toggleSelection = useCallback((emailId: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(emailId)) next.delete(emailId);
      else next.add(emailId);
      return next;
    });
  }, []);

  const enterSelectionMode = useCallback((emailId: string) => {
    setIsSelectionMode(true);
    setSelectedIds((prev) => {
      if (prev.has(emailId) && prev.size === 1) {
        return prev;
      }

      return new Set([emailId]);
    });
  }, []);

  const handlePin = useCallback(async (emailId: string, nextPinned: boolean) => {
    if (!onPin) return;

    setOptimisticPinnedIds((prev) => {
      const next = new Set(prev);
      if (nextPinned) {
        next.add(emailId);
      } else {
        next.delete(emailId);
      }
      return next;
    });

    try {
      await onPin(emailId, nextPinned);
    } catch (error) {
      setOptimisticPinnedIds((prev) => {
        const next = new Set(prev);
        if (nextPinned) {
          next.delete(emailId);
        } else {
          next.add(emailId);
        }
        return next;
      });

      // The caller has already reported the failure; rolling back the
      // optimistic icon is all that is left to do here.
      console.warn("[pin] update failed, reverted", error);
    }
  }, [onPin]);

  const moreRowsExist = searchResults ? searchResults.emails.length < searchResults.total_count : Boolean(hasMore);

  function selectAll() {
    setSelectedIds(new Set(displayEmails.map((e) => e.id)));
  }

  function clearSelection() {
    setSelectedIds(new Set());
    setIsSelectionMode(false);
  }

  async function handleBatchMarkRead() {
    try {
      const ids = Array.from(selectedIds);
      await api.batchMarkRead({ email_ids: ids });
      applyEmailPatch(ids, { is_read: true }, "markRead");
      toast("success", t("email.batchMarkedRead", { count: selectedIds.size }));
      clearSelection();
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.list.batchFailed")));
    }
  }

  async function handleBatchMarkUnread() {
    try {
      const ids = Array.from(selectedIds);
      await api.batchMarkUnread({ email_ids: ids });
      applyEmailPatch(ids, { is_read: false }, "markUnread");
      toast("success", t("email.batchMarkedUnread", { count: selectedIds.size }));
      clearSelection();
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.list.batchFailed")));
    }
  }

  async function handleBatchDelete() {
    const ids = Array.from(selectedIds);
    const listed = ids.map((id) => emailById.get(id)).filter((email): email is EmailSummary => email !== undefined);
    if (onDeleteEmails && listed.length === ids.length) {
      // Like a single delete: moving to Trash is undoable, so it does not ask; the app asks only
      // when the delete would be permanent (Trash itself, or an account without one).
      const restore = takeBatchFromSearchResults(ids);
      clearSelection();
      onDeleteEmails(listed, restore);
      return;
    }
    const ok = await confirm({
      title: t("email.batchDeleteTitle"),
      message: t("email.batchDeleteConfirm"),
      confirmLabel: t("common.delete"),
      danger: true,
    });
    if (!ok) return;
    try {
      const ids = Array.from(selectedIds);
      await deleteOrConfirmPermanent(api, ids, confirmNoTrashDelete);
      setSearchResults((prev) => removeEmailsFromSearchResult(prev, ids));
      onEmailsRemoved?.(ids);
      void emitMailUpdatedBatch(ids, "delete");
      toast("success", t("email.batchDeleted", { count: selectedIds.size }));
      clearSelection();
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.batchFailed")));
    }
  }

  // Like Gmail: Star when any selected email is unstarred (stars them all), else Unstar them all.
  const selectionHasUnstarred = Array.from(selectedIds).some((id) => !emailById.get(id)?.is_starred);

  async function handleBatchStar() {
    // The backend flips each email's star, so only the emails that must change are sent.
    const ids = Array.from(selectedIds);
    const star = ids.some((id) => !emailById.get(id)?.is_starred);
    const changing = ids.filter((id) => Boolean(emailById.get(id)?.is_starred) !== star);
    try {
      if (changing.length > 0) {
        await api.batchToggleStar({ email_ids: changing });
        applyEmailPatch(changing, { is_starred: star }, "toggleStar");
      }
      toast("success", star
        ? t("email.batchStarred", { count: ids.length })
        : t("email.batchUnstarred", { count: ids.length }));
      clearSelection();
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.batchFailed")));
    }
  }

  /** Each email goes to its own account's Archive folder, as single archive does. */
  const groupByArchiveFolder = useCallback((ids: Iterable<string>) => {
    const idsByTarget = new Map<string, string[]>();
    for (const id of ids) {
      const emailAccountId = emailById.get(id)?.account_id;
      const target = (emailAccountId ? archiveFolderIdByAccount.get(emailAccountId) : undefined) ?? archiveFolderId;
      if (!target) continue;
      const group = idsByTarget.get(target);
      if (group) group.push(id);
      else idsByTarget.set(target, [id]);
    }
    return idsByTarget;
  }, [archiveFolderId, archiveFolderIdByAccount, emailById]);

  /**
   * Hands grouped moves to the app's Undo flow. Returns false when the app has none, or when an
   * email is no longer listed, so the caller moves them itself.
   */
  const moveWithUndo = useCallback((idsByTarget: Map<string, string[]>, message: (count: number) => string) => {
    if (!onMoveEmailsWithUndo) return false;
    const groups = Array.from(idsByTarget, ([target, ids]) => ({
      target,
      emails: ids.map((id) => emailById.get(id)).filter((email): email is EmailSummary => email !== undefined),
      ids,
    }));
    if (groups.some((group) => group.emails.length !== group.ids.length)) return false;
    const ids = groups.flatMap((group) => group.ids);
    const restore = takeBatchFromSearchResults(ids);
    onMoveEmailsWithUndo(
      groups.flatMap((group) => group.emails),
      groups.length === 1 ? groups[0].target : idsByTarget,
      message(ids.length),
      restore,
    );
    return true;
  }, [emailById, onMoveEmailsWithUndo, takeBatchFromSearchResults]);

  async function handleBatchArchive() {
    if (!archiveFolderId) return;
    const idsByTarget = groupByArchiveFolder(selectedIds);
    if (moveWithUndo(idsByTarget, (count) => t("email.batchArchived", { count }))) {
      clearSelection();
      return;
    }
    const archived: string[] = [];
    try {
      // Folders are independent, so their moves run together; a failed folder keeps its emails
      // while the folders that moved are still removed below.
      const failure = await archiveByTarget(idsByTarget, archived);
      if (failure) throw failure.reason;
      toast("success", t("email.batchArchived", { count: archived.length }));
      clearSelection();
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.batchFailed")));
    } finally {
      if (archived.length > 0) {
        setSearchResults((prev) => removeEmailsFromSearchResult(prev, archived));
        onEmailsRemoved?.(archived);
        void emitMailUpdatedBatch(archived, "move");
      }
    }
  }

  const lastToggleSelectSeqRef = useRef<number>(-1);
  useEffect(() => {
    if (!toggleSelectRequest || toggleSelectRequest.seq === lastToggleSelectSeqRef.current) return;
    lastToggleSelectSeqRef.current = toggleSelectRequest.seq;
    toggleSelection(toggleSelectRequest.emailId);
  }, [toggleSelectRequest, toggleSelection]);

  const handleArchiveSection = useCallback(async (sectionKey: SmartSectionKey, sectionIds: string[]) => {
    if (sectionIds.length === 0) return;
    const idsByTarget = groupByArchiveFolder(sectionIds);
    if (idsByTarget.size === 0) return;
    const section = t(`smartInbox.${sectionKey === "personal" ? "priority" : sectionKey === "notification" ? "notifications" : sectionKey === "newsletter" ? "newsletters" : sectionKey === "promotion" ? "promotions" : "pinned"}`);
    if (moveWithUndo(idsByTarget, (count) => t("smartInbox.archivedSection", { count, section }))) return;
    const archived: string[] = [];
    try {
      const failure = await archiveByTarget(idsByTarget, archived);
      if (failure) throw failure.reason;
      if (archived.length > 0) {
        toast("success", t("smartInbox.archivedSection", { count: archived.length, section }));
      }
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.batchFailed")));
    } finally {
      // Folders that moved leave the list even when another folder's move failed.
      if (archived.length > 0) {
        onEmailsRemoved?.(archived);
        void emitMailUpdatedBatch(archived, "move");
      }
    }
  }, [groupByArchiveFolder, moveWithUndo, onEmailsRemoved, t, toast]);

  const onUnsnoozeRow = useCallback((id: string) => {
    void handleUnsnooze(id);
  }, [handleUnsnooze]);

  const onClearReminderRow = useCallback((id: string) => {
    void handleClearReminder(id);
  }, [handleClearReminder]);

  const onBlockSenderRow = useCallback((id: string) => {
    void handleBlockSender(id);
  }, [handleBlockSender]);

  const onArchiveSectionRow = useCallback(
    (sectionKey: SmartSectionKey, sectionIds: string[]) => {
      void handleArchiveSection(sectionKey, sectionIds);
    },
    [handleArchiveSection],
  );

  const appliedSearchRequest = useRef<{query: string} | null>(null);
  useEffect(() => {
    if (searchRequest && appliedSearchRequest.current !== searchRequest) {
      applySearchState(searchRequest.query, {});
    }
  }, [searchRequest, applySearchState]);

  // eslint-disable-next-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (debounceRef.current) {
      clearTimeout(debounceRef.current);
    }
    if (searchRequest && appliedSearchRequest.current !== searchRequest && searchQuery === searchRequest.query && !hasFilters) {
      appliedSearchRequest.current = searchRequest;
      setSearchLoading(true);
      void runSearch(searchQuery);
      return;
    }
    if (normalized.length >= 2 || naturalLanguage || hasFilters) {
      setSearchLoading(true);
      debounceRef.current = setTimeout(async () => {
        void runSearch(searchQuery);
      }, 300);
    } else {
      setSearchResults(null);
      setSearchLoading(false);
    }
    return () => {
      if (debounceRef.current) {
        clearTimeout(debounceRef.current);
      }
    };
  }, [searchQuery, effectiveSearchScope, normalized, naturalLanguage, hasFilters, searchFilters, accountId, folderId, searchRequest]);

  useEffect(() => {
    const visibleEmailIds = new Set(displayEmails.map((email) => email.id));

    setOptimisticPinnedIds((prev) => {
      let changed = false;
      const next = new Set<string>();

      for (const id of prev) {
        if (visibleEmailIds.has(id)) {
          next.add(id);
        } else {
          changed = true;
        }
      }

      return changed ? next : prev;
    });
  }, [displayEmails]);

  useEffect(() => {
    if (!isMobile) {
      setIsSelectionMode(false);
      return;
    }

    if (selectedIds.size === 0) {
      setIsSelectionMode(false);
    }
  }, [isMobile, selectedIds]);

  useEffect(() => {
    if (!isSearchFocused) {
      return;
    }

    function handlePointerDown(event: MouseEvent) {
      if (!searchContainerRef.current?.contains(event.target as Node)) {
        setIsSearchFocused(false);
      }
    }

    document.addEventListener("mousedown", handlePointerDown);

    return () => {
      document.removeEventListener("mousedown", handlePointerDown);
    };
  }, [isSearchFocused]);

  useEffect(() => {
    if (!hasMore || !onLoadMore || loading || searchResults) return;
    const sentinel = sentinelRef.current;
    if (!sentinel) return;

    const observer = new IntersectionObserver(
      (entries) => {
        if (entries[0]?.isIntersecting) {
          onLoadMore();
        }
      },
      { rootMargin: '200px' }
    );

    observer.observe(sentinel);
    return () => observer.disconnect();
  }, [hasMore, onLoadMore, loading, searchResults]);

  const virtualizer = useVirtualizer({
    count: displayEmails.length,
    getScrollElement: () => parentRef.current,
    estimateSize: () => {
      if (isMobile) {
        return 116;
      }

      return density === 'compact' ? 62 : 82;
    },
    initialRect: { width: 0, height: 600 },
    overscan: 3,
    getItemKey: (index) => displayEmails[index]?.id ?? index,
    // Rows report their real height (wrapping, phone layout, account marks). A row with no layout
    // box (the list pane or tab is hidden, or jsdom) keeps its estimate until it is shown, when the
    // observer measures it again.
    measureElement: (element, entry, instance) =>
      element.getClientRects().length > 0
        ? measureElement(element, entry, instance)
        : (instance.options.estimateSize(Number((element as HTMLElement).dataset.index ?? 0))),
  });
  const virtualRows = virtualizer.getVirtualItems();

  // Roving tabindex: one row is the list's Tab stop (the last focused, else the open message,
  // else the first); arrow keys move it and scroll the virtual list to the row.
  const [focusedRowId, setFocusedRowId] = useState<string | null>(null);
  const tabStopId = (focusedRowId && displayEmails.some((email) => email.id === focusedRowId))
    ? focusedRowId
    : (selectedEmailId && displayEmails.some((email) => email.id === selectedEmailId))
      ? selectedEmailId
      : displayEmails[0]?.id ?? null;
  const displayEmailsRef = useRef(displayEmails);
  displayEmailsRef.current = displayEmails;
  const handleRowNavigate = useCallback((emailId: string, key: RowNavigationKey) => {
    const emails = displayEmailsRef.current;
    const index = emails.findIndex((email) => email.id === emailId);
    const target = rowNavigationTarget(index, emails.length, key);
    const targetId = emails[target]?.id;
    if (!targetId || target === index) return;
    setFocusedRowId(targetId);
    virtualizer.scrollToIndex(target, { align: "auto" });
    const focusRow = (attempt: number) => {
      const rows = parentRef.current?.querySelectorAll<HTMLElement>("[data-email-row-id]") ?? [];
      const row = Array.from(rows).find((candidate) => candidate.dataset.emailRowId === targetId);
      if (row) row.focus();
      else if (attempt < 5) requestAnimationFrame(() => focusRow(attempt + 1));
    };
    focusRow(0);
  }, [virtualizer]);

  return (
    <div className="flex h-full w-full flex-col bg-card/55">
      <div className="relative border-b border-border/60 bg-card/75 px-4 pb-3 pt-4 backdrop-blur-xl">
        <div ref={searchContainerRef} className="flex flex-col gap-3">
          {/* Title and count get the row's free width (the view toggle sits with the scope below), so a
              narrow list never cuts the mailbox name short or breaks the count across lines. */}
          <div className="flex items-center justify-between gap-3">
            <div className="min-w-0 flex-1">
              <h1 className="truncate text-lg font-semibold tracking-tight text-foreground">{mailboxLabel}</h1>
              {!showsSyncErrorCard && (
                <p className="truncate text-xs text-muted-foreground">
                  {isSearchActive && searchResults
                    ? formatSearchCount(searchResults.total_count)
                    : t("email.list.messageCount", { count: displayEmails.length })}
                </p>
              )}
            </div>
            <div className="flex shrink-0 items-center gap-1.5" role="toolbar" aria-label={t("a11y.globalActions")}>
              {onSync && (
                <button
                  type="button"
                  onClick={onSync}
                  disabled={syncBusy}
                  className={cn(
                    "mail-pressable flex items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary disabled:opacity-50",
                    isMobile ? "h-11 w-11" : "h-9 w-9 pointer-coarse:h-11 pointer-coarse:w-11",
                  )}
                  aria-label={t("app.syncFolders")}
                  title={t("app.syncFolders")}
                >
                  <RefreshCw size={15} className={syncBusy ? "animate-spin" : undefined} />
                </button>
              )}
              {onCompose && (
                <button
                  type="button"
                  onClick={onCompose}
                  disabled={composeDisabled}
                  className={cn(
                    "mail-pressable flex items-center gap-2 rounded-lg bg-primary px-3.5 text-sm font-semibold text-primary-foreground shadow-sm hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 disabled:opacity-50",
                    isMobile ? "h-11" : "h-9 pointer-coarse:h-11",
                  )}
                  aria-label={t("app.compose")}
                  title={t("app.compose")}
                >
                  <PenLine size={15} />
                  <span>{t("app.compose")}</span>
                </button>
              )}
            </div>
          </div>
          <div className="flex items-center gap-2">
            <div className={cn("relative flex min-w-0 flex-1 items-center rounded-xl border border-border/60 bg-background/70 shadow-sm", isMobile ? "h-12 gap-0 pl-3 pr-0.5" : "h-10 gap-2 px-3 pointer-coarse:h-12", "transition-colors hover:border-foreground/20 focus-within:border-primary/50 focus-within:bg-background")}>
              <Search size={16} className="shrink-0 text-muted-foreground" />
              <input
                type="text"
                placeholder={t("search.placeholder")}
                value={searchQuery}
                onChange={(e) => { setSearchQuery(e.target.value); setShowAutocomplete(true); }}
                onFocus={() => { setIsSearchFocused(true); setShowAutocomplete(true); }}
                data-mail-search-input
                aria-label={t("a11y.searchEmails")}
                className={cn("min-w-0 flex-1 bg-transparent text-sm text-foreground placeholder:text-muted-foreground focus-visible:outline-none", isMobile && "h-11 pl-2")}
              />
              <AdvancedSearchPanel filters={searchFilters} onChange={setSearchFilters} touch={isMobile} />
              <button
                type="button"
                onClick={() => {
                  // This button always asks in natural language; that mode is
                  // selected by a leading "?".
                  const trimmed = searchQuery.trim();
                  const query = trimmed.startsWith("?") ? searchQuery : `? ${trimmed}`;
                  setSearchQuery(query);
                  setSearchLoading(true);
                  void runSearch(query);
                }}
                className={cn(
                  "mail-pressable flex shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary",
                  isMobile ? "h-11 w-11" : "h-7 w-7 pointer-coarse:h-11 pointer-coarse:w-11",
                )}
                title={t("email.naturalLanguageSearch")}
                aria-label={t("email.askAboutMail")}
              >
                <Sparkles size={14} />
              </button>
              {searchLoading && <Loader2 size={14} className="animate-spin text-muted-foreground" />}
               <SearchAutocomplete
                 query={searchQuery}
                 onSelect={(newQuery) => { setSearchQuery(newQuery); setShowAutocomplete(false); }}
                 visible={showAutocomplete && isSearchFocused && !shouldShowIdlePanel}
                 onDismiss={() => setShowAutocomplete(false)}
                 recentSearches={autocompleteRecentSearches}
               />
            </div>
          </div>
          {activeOperators.length > 0 && (
            <div className="flex flex-wrap gap-1 px-1">
              {activeOperators.map((op) => (
                <span
                  key={op}
                  className={cn("rounded-md bg-primary/10 px-1.5 py-0.5 font-semibold text-primary", isMobile ? "text-xs" : "text-[10px]")}
                >
                  {op}
                </span>
              ))}
            </div>
          )}
          <div className="flex items-center justify-between gap-3 px-1">
            <div className="flex min-w-0 items-center gap-2">
              <span className="sr-only">{t("search.scope")}</span>
              <Select
                value={effectiveSearchScope}
                onChange={(value) => setSearchScope(value as SearchScope)}
                options={scopeOptions}
                className="min-w-[8.5rem]"
                triggerClassName={isMobile ? "h-11" : undefined}
              />
            </div>
            {isSearchActive && searchResults ? (
              <div className="text-right text-xs text-muted-foreground">
                <span className="font-medium text-foreground">{formatSearchCount(searchResults.total_count)}</span>
                <span className="ml-1.5">{t("search.inScope", { scope: searchScopeLabel })}</span>
              </div>
            ) : isInboxView && smartCategory == null && (
              <div
                role="group"
                aria-label={t("email.inboxMode.label")}
                className="inline-flex shrink-0 items-center rounded-lg border border-border/70 bg-background/70 p-0.5"
              >
                {(["smart", "classic"] as const).map((mode) => (
                  <button
                    key={mode}
                    type="button"
                    aria-pressed={inboxMode === mode}
                    onClick={() => handleInboxModeChange(mode)}
                    className={cn(
                      "flex items-center rounded-md font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary",
                      isMobile ? "h-11 min-w-11 justify-center px-3 text-sm" : "h-7 px-2.5 text-xs pointer-coarse:min-h-11",
                      inboxMode === mode
                        ? "bg-accent text-foreground"
                        : "text-muted-foreground hover:text-foreground",
                    )}
                  >
                    {t(`email.inboxMode.${mode}`)}
                  </button>
                ))}
              </div>
            )}
          </div>

          {shouldShowIdlePanel && (
            <div className="rounded-2xl border border-border bg-card/40 p-3 shadow-sm">
              <div className="flex flex-col gap-4">
                <div className="flex items-start justify-between gap-3">
                  <div>
                    <p className="text-sm font-medium text-foreground">{t("search.idleTitle")}</p>
                    <p className="mt-1 text-xs text-muted-foreground">
                      {t("search.idleBodyStart")} <span className="font-medium text-foreground">?</span>{" "}
                      {t("search.idleBodyEnd")}
                    </p>
                  </div>
                  <span className={cn("rounded-full border border-border bg-background px-2 py-1 font-medium uppercase tracking-[0.16em] text-muted-foreground", smallText)}>
                    {searchScopeLabel}
                  </span>
                </div>

                {recentSearches.length > 0 && (
                  <section className="flex flex-col gap-2">
                    <div className="flex items-center justify-between gap-2">
                      <p className="text-xs font-medium uppercase tracking-[0.16em] text-muted-foreground">
                        {t("search.recentSearches")}
                      </p>
                      <span className={cn("text-muted-foreground", smallText)}>{t("search.recentSavedHint")}</span>
                    </div>
                    <div className="flex flex-wrap gap-2">
                      {recentSearches.map((entry) => (
                        <button
                          key={`${entry.query}-${JSON.stringify(entry.filters)}`}
                          type="button"
                          onClick={() => handleRecentSearchSelect(entry)}
                          className="rounded-full focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
                          title={formatRecentSearchLabel(entry)}
                        >
                          <Badge
                            variant="outline"
                            className="cursor-pointer border-border bg-background/80 px-3 py-1 text-left text-foreground transition-colors hover:bg-accent"
                          >
                            {formatRecentSearchLabel(entry)}
                          </Badge>
                        </button>
                      ))}
                    </div>
                  </section>
                )}

                <section className="flex flex-col gap-2">
                  <p className="text-xs font-medium uppercase tracking-[0.16em] text-muted-foreground">
                    {t("search.operatorsTitle")}
                  </p>
                  <div className="grid grid-cols-2 gap-x-4 gap-y-1">
                    {SEARCH_OPERATORS.map((op) => (
                      <button
                        key={op.prefix}
                        type="button"
                        onClick={() => { setSearchQuery(op.prefix); }}
                        className="flex items-center gap-2 rounded-lg px-2 py-1.5 text-left transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
                      >
                        <code className={cn("rounded bg-primary/10 px-1.5 py-0.5 font-semibold text-primary", smallText)}>
                          {op.prefix}
                        </code>
                        <span className={cn("truncate text-muted-foreground", smallText)}>{op.example}</span>
                      </button>
                    ))}
                  </div>
                </section>

                <section className="flex flex-col gap-2">
                  <p className="text-xs font-medium uppercase tracking-[0.16em] text-muted-foreground">
                    {t("search.tipsTitle")}
                  </p>
                  <div className="grid gap-2 sm:grid-cols-2 xl:grid-cols-3">
                    {SEARCH_TIPS.map((tip) => (
                      <button
                        key={tip.id}
                        type="button"
                        onClick={() => handleSearchTipSelect(tip)}
                        className="rounded-xl border border-border bg-background/80 px-3 py-2 text-left transition-colors hover:border-foreground/20 hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
                      >
                        <div className="flex items-center gap-2">
                          <span className={cn("rounded-lg bg-primary/10 px-2 py-1 font-medium text-primary", smallText)}>
                            {tip.label}
                          </span>
                          {tip.query ? (
                            <span className={cn("truncate text-muted-foreground", smallText)}>{tip.query}</span>
                          ) : null}
                        </div>
                        <p className="mt-2 text-xs leading-5 text-muted-foreground">{tip.description}</p>
                      </button>
                    ))}
                  </div>
                </section>
              </div>
            </div>
          )}
        </div>
      </div>

      {isSearchActive && searchResults && (
        <div className="border-b border-border bg-card/40 px-3 py-2">
          <div className="flex items-center justify-between gap-3">
            <div className="min-w-0">
              <p className="text-sm font-medium text-foreground">
                {t("search.resultsTitle")}
              </p>
              <p className="text-xs text-muted-foreground">
                {formatSearchCount(searchResults.total_count)} {t("search.inScope", { scope: searchScopeLabel })}
                {naturalLanguage ? (
                  <>
                    {` ${t("search.forQuery")} `}
                    <span className="font-medium text-foreground">{t("search.naturalLanguageSearch")}</span>
                  </>
                ) : normalized ? (
                  <>
                    {` ${t("search.forQuery")} `}
                    <span className="font-medium text-foreground">"{normalized}"</span>
                  </>
                ) : null}
              </p>
            </div>
            <div className="flex shrink-0 items-center gap-2">
              {!naturalLanguage && serverSearchSupported && (
                <button
                  type="button"
                  disabled={remoteSearchLoading}
                  onClick={() => void handleSearchServer()}
                  className="mail-pressable inline-flex h-7 items-center gap-1.5 rounded-md border border-border bg-background px-2.5 text-xs font-medium text-foreground transition-colors hover:bg-surface-hover disabled:opacity-50 pointer-coarse:min-h-11"
                >
                  {remoteSearchLoading ? (
                    <Loader2 size={12} className="animate-spin" />
                  ) : (
                    <Cloud size={12} className="text-primary" />
                  )}
                  <span>
                    {remoteSearchLoading ? t("search.searchingServer") : t("search.searchServer")}
                  </span>
                </button>
              )}
              {searchLoading && <Loader2 size={14} className="animate-spin text-muted-foreground" />}
              {!showSaveSearch ? (
                <button
                  type="button"
                  onClick={() => { setSaveSearchName(""); setShowSaveSearch(true); }}
                  className="mail-pressable flex h-7 w-7 items-center justify-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11 pointer-coarse:w-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
                  title={t("search.saveSearch")}
                  aria-label={t("search.saveSearch")}
                >
                  <Bookmark size={14} />
                </button>
              ) : (
                <div className="flex items-center gap-1">
                  <input
                    ref={saveSearchInputRef}
                    type="text"
                    value={saveSearchName}
                    onChange={(e) => setSaveSearchName(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") void handleSaveSearch();
                      if (e.key === "Escape") setShowSaveSearch(false);
                    }}
                    placeholder={t("search.searchName")}
                    className="w-32 rounded-md bg-background px-2 py-1 text-xs text-foreground outline-none ring-1 ring-border focus:ring-primary pointer-coarse:min-h-11"
                  />
                  <button
                    type="button"
                    onClick={() => void handleSaveSearch()}
                    disabled={!saveSearchName.trim()}
                    className="rounded-md bg-primary px-2 py-1 text-xs font-medium text-primary-foreground transition-colors hover:bg-primary/90 disabled:opacity-50 pointer-coarse:min-h-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
                  >
                    {t("common.save")}
                  </button>
                  <button
                    type="button"
                    onClick={() => setShowSaveSearch(false)}
                    aria-label={t("common.cancel")}
                    title={t("common.cancel")}
                    className="mail-pressable flex h-6 w-6 pointer-coarse:h-11 pointer-coarse:w-11 items-center justify-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground"
                  >
                    <X size={12} />
                  </button>
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {smartCategory != null && onSmartCategoryChange && (
        <div className="flex items-center gap-1 border-b border-border px-3 py-2">
          {(["personal", "notification", "newsletter", "promotion"] as const).map((cat) => (
            <button
              key={cat}
              type="button"
              onClick={() => onSmartCategoryChange(cat)}
              className={`rounded-lg px-3 py-1.5 text-xs font-medium transition-colors pointer-coarse:min-h-11 ${
                smartCategory === cat
                  ? "bg-primary/15 text-primary ring-1 ring-inset ring-primary/20"
                  : "text-muted-foreground hover:bg-surface-hover hover:text-foreground"
              }`}
            >
              {t(`email.list.categories.${cat}`)}
            </button>
          ))}
        </div>
      )}

      {batchMode && (
        <div className={cn(
          "flex items-center gap-2 border-b border-primary/20 bg-primary/5 px-4 py-2.5 shadow-sm",
          isMobile && "sticky top-0 z-10 min-h-14 flex-wrap gap-1.5 bg-background/95 px-4 py-3 backdrop-blur",
        )}>
          <button
            type="button"
            onClick={clearSelection}
            className={cn(
              "mail-pressable rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              isMobile ? "flex h-11 items-center px-3" : "p-1",
            )}
            aria-label={t("email.batch.clearSelection")}
          >
            <X size={14} />
            {isMobile && <span className="ml-2 text-sm">{t("email.batch.cancel")}</span>}
          </button>
          <span className="text-sm font-semibold text-foreground">{t("email.batch.selected", { count: selectedIds.size })}</span>
          {selectedIds.size < displayEmails.length && (
            // Only the loaded rows can be selected; when more pages exist the label says so.
            <button
              type="button"
              onClick={selectAll}
              className={cn(
                "rounded-md font-medium text-primary hover:bg-primary/10",
                isMobile ? "flex h-11 items-center px-3 text-sm" : "px-2 py-1 text-xs pointer-coarse:min-h-11",
              )}
            >
              {moreRowsExist
                ? t("email.batch.selectLoaded", { count: displayEmails.length })
                : t("email.batch.selectAll")}
            </button>
          )}
          <div className="flex-1" />
          <button
            type="button"
            onClick={() => void handleBatchMarkRead()}
            className={cn(
              "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              isMobile ? "flex h-11 min-w-11 items-center justify-center rounded-lg px-3" : "mail-pressable flex h-8 w-8 items-center justify-center rounded-md",
            )}
            title={t("email.row.markRead")}
            aria-label={t("email.row.markRead")}
          >
            <MailOpen size={14} />
            {isMobile && <span className="ml-2 text-xs font-medium">{t("email.batch.read")}</span>}
          </button>
          <button
            type="button"
            onClick={() => void handleBatchMarkUnread()}
            className={cn(
              "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              isMobile ? "flex h-11 min-w-11 items-center justify-center rounded-lg px-3" : "mail-pressable flex h-8 w-8 items-center justify-center rounded-md",
            )}
            title={t("email.row.markUnread")}
            aria-label={t("email.row.markUnread")}
          >
            <Mail size={14} />
            {isMobile && <span className="ml-2 text-xs font-medium">{t("email.batch.unread")}</span>}
          </button>
          <button
            type="button"
            onClick={() => void handleBatchStar()}
            className={cn(
              "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              isMobile ? "flex h-11 min-w-11 items-center justify-center rounded-lg px-3" : "mail-pressable flex h-8 w-8 items-center justify-center rounded-md",
            )}
            title={selectionHasUnstarred ? t("email.row.star") : t("email.row.unstar")}
            aria-label={selectionHasUnstarred ? t("email.row.star") : t("email.row.unstar")}
          >
            <Star size={14} className={selectionHasUnstarred ? undefined : "fill-amber-400 text-amber-400"} />
            {isMobile && <span className="ml-2 text-xs font-medium">{selectionHasUnstarred ? t("email.row.star") : t("email.row.unstar")}</span>}
          </button>
          {onBatchSnooze && (
            <button
              type="button"
              onClick={() => {
                const ids = Array.from(selectedIds);
                if (ids.length > 0) {
                  onBatchSnooze(ids);
                  clearSelection();
                }
              }}
              className={cn(
                "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                isMobile ? "flex h-11 min-w-11 items-center justify-center rounded-lg px-3" : "mail-pressable flex h-8 w-8 items-center justify-center rounded-md",
              )}
              title={t("email.batch.snooze")}
              aria-label={t("email.batch.snooze")}
            >
              <Clock size={14} />
              {isMobile && <span className="ml-2 text-xs font-medium">{t("email.batch.snooze")}</span>}
            </button>
          )}
          {archiveFolderId && (
            <button
              type="button"
              onClick={() => void handleBatchArchive()}
              className={cn(
                "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                isMobile ? "flex h-11 min-w-11 items-center justify-center rounded-lg px-3" : "mail-pressable flex h-8 w-8 items-center justify-center rounded-md",
              )}
              title={t("email.row.archive")}
              aria-label={t("email.row.archive")}
            >
              <Archive size={14} />
              {isMobile && <span className="ml-2 text-xs font-medium">{t("email.row.archive")}</span>}
            </button>
          )}
          <button
            type="button"
            onClick={() => void handleBatchDelete()}
            className={cn(
              "text-muted-foreground hover:bg-destructive/10 hover:text-destructive",
              isMobile ? "flex h-11 min-w-11 items-center justify-center rounded-lg px-3" : "mail-pressable flex h-8 w-8 items-center justify-center rounded-md",
            )}
            title={t("email.row.delete")}
            aria-label={t("email.row.delete")}
          >
            <Trash2 size={14} />
            {isMobile && <span className="ml-2 text-xs font-medium">{t("email.row.delete")}</span>}
          </button>
        </div>
      )}

      {isInboxView && !isSearchActive && (
        <GatekeeperBanner
          accountId={accountId}
          onDecision={() => onRefreshList?.()}
          onPreviewEmail={onSelectEmail}
        />
      )}

      <div
        ref={parentRef}
        className="flex-1 overflow-y-auto overscroll-y-contain bg-card/35"
        style={{
          contain: "strict",
          paddingBottom: isMobile && keyboardVisible ? keyboardHeight : undefined,
        }}
        {...(isMobile ? pullToRefreshBindings : {})}
      >
        {loading && emails.length === 0 ? (
          <EmailListSkeleton />
        ) : shouldShowIdlePanel ? (
          <div className="px-3 pb-6 pt-4 text-center text-sm text-muted-foreground">
            {t("email.listIdle")}
          </div>
        ) : showsSyncErrorCard ? (
          <div role="alert" className="flex items-center justify-center px-6 py-12">
            <div className="max-w-sm rounded-2xl border border-destructive/30 bg-destructive/10 px-6 py-5 text-center">
              <h3 className="font-semibold text-foreground">{t("email.syncFailedTitle")}</h3>
              <p className="mt-2 text-sm leading-6 text-muted-foreground">{t("email.syncFailedBody")}</p>
              <details className="group mt-2 text-xs text-muted-foreground">
                <summary className="cursor-pointer select-none">{t("email.syncFailedDetails")}</summary>
                <p className="mt-1 hidden select-text break-words group-open:block">{syncError}</p>
              </details>
              {onSync && (
                <button
                  type="button"
                  onClick={onSync}
                  className={cn(
                    "mx-auto mt-4 flex items-center justify-center rounded-xl bg-primary px-4 text-sm font-semibold text-primary-foreground hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
                    isMobile ? "h-11" : "h-9 pointer-coarse:h-11",
                  )}
                >
                  {t("email.syncFailedRetry")}
                </button>
              )}
            </div>
          </div>
        ) : displayEmails.length === 0 ? (
          <div className="flex items-center justify-center py-12">
            <EmptyState
              title={normalized || hasFilters
                ? t("email.noResultsTitle", { query: searchQuery || t("email.currentFilters") })
                : isInboxView
                  ? t("email.allCaughtUpTitle")
                  : t("email.emptyFolderTitle", { mailbox: mailboxLabel })}
              // "All caught up" is an Inbox idea; an empty Sent, Drafts or Trash just has no mail.
              description={normalized || hasFilters ? t("email.noResultsBody") : t("email.allCaughtUpBody")}
              icon={normalized || hasFilters
                ? <Search size={28} className="text-muted-foreground" />
                : isInboxView ? <CheckCircle2 size={28} className="text-muted-foreground" /> : undefined}
            />
          </div>
        ) : (
          <>
             {(isMobile || isRefreshing || isPulling) && (
               <div
                 className="flex items-center justify-center overflow-hidden transition-[height,opacity] duration-200"
                 style={{
                   height: isRefreshing ? 56 : Math.min(56, pullDistance),
                   opacity: isRefreshing || isPulling ? 1 : 0,
                 }}
               >
                 <div
                   className="flex h-9 w-9 items-center justify-center rounded-full border border-border bg-background shadow-sm"
                   style={{ transform: `scale(${0.8 + pullProgress * 0.2})` }}
                   aria-hidden={!isRefreshing}
                 >
                   <Loader2
                     size={16}
                     className={cn("text-muted-foreground", (isRefreshing || isPulling) && "animate-spin")}
                     style={{ animationDuration: isRefreshing ? "0.8s" : "1.6s" }}
                   />
                 </div>
               </div>
             )}
             {isInboxView && !isSearchActive && smartCategory == null && inboxMode === "smart" ? (
               <SmartInboxList
                 emails={displayEmails}
                 pinnedIds={optimisticPinnedIds}
                 scrollElementRef={parentRef}
                 estimateRowHeight={isMobile ? 116 : density === "compact" ? 62 : 82}
                 onArchiveSection={(archiveFolderId || (archiveFolders && archiveFolders.length > 0)) ? onArchiveSectionRow : undefined}
                 renderRow={(email) => (
                   <EmailRow
                     email={email}
                     isPinned={optimisticPinnedIds.has(email.id) || Boolean(email.is_pinned)}
                     selectedEmailId={selectedEmailId}
                     highlightQuery={highlightQuery}
                     selectedIds={selectedIds}
                     batchMode={batchMode}
                     isMobile={isMobile}
                     density={density}
                     onSelectEmail={onSelectEmail}
                     onToggleStar={onToggleStar}
                     archiveFolderId={archiveFolderIdByAccount.get(email.account_id) ?? archiveFolderId}
                     folderId={folderId}
                     onPin={handlePin}
                     onSnooze={onSnooze}
                     onUnsnooze={onUnsnoozeRow}
                     onClearReminder={onClearReminderRow}
                     onReply={onReply}
                     onForward={onForward}
                     onBlockSender={onBlockSenderRow}
                     onArchive={handleArchive}
                     onDelete={handleDelete}
                     onToggleRead={handleToggleRead}
                     toggleSelection={toggleSelection}
                     enterSelectionMode={enterSelectionMode}
                     account={rowAccounts?.get(email.account_id)}
                     isTabStop={email.id === tabStopId}
                     onRowNavigate={handleRowNavigate}
                     onRowFocus={setFocusedRowId}
                   />
                 )}
               />
             ) : (
             <div role="grid" aria-label={t("a11y.emailList")} style={{ height: virtualizer.getTotalSize(), width: "100%", position: "relative", willChange: "transform" }}>
               {virtualRows.map((virtualRow) => {
                 const email = displayEmails[virtualRow.index];

                 return (
                    <div
                      key={email.id}
                      // Rows are as tall as their content (wrapping, phone layout, account marks), so each
                      // reports its real height instead of relying on the estimate.
                      data-index={virtualRow.index}
                      ref={virtualizer.measureElement}
                      style={{
                       position: "absolute",
                       top: 0,
                      left: 0,
                      width: "100%",
                      transform: `translateY(${virtualRow.start}px)`,
                    }}
                  >
                      <EmailRow
                        email={email}
                        isPinned={optimisticPinnedIds.has(email.id) || Boolean(email.is_pinned)}
                        selectedEmailId={selectedEmailId}
                        highlightQuery={highlightQuery}
                        selectedIds={selectedIds}
                        batchMode={batchMode}
                        isMobile={isMobile}
                        density={density}
                        onSelectEmail={onSelectEmail}
                       onToggleStar={onToggleStar}
                      archiveFolderId={archiveFolderIdByAccount.get(email.account_id) ?? archiveFolderId}
                      folderId={folderId}
                       onPin={handlePin}
                      onSnooze={onSnooze}
                      onUnsnooze={onUnsnoozeRow}
                      onClearReminder={onClearReminderRow}
                      onReply={onReply}
                      onForward={onForward}
                      onBlockSender={onBlockSenderRow}
                      onArchive={handleArchive}
                       onDelete={handleDelete}
                       onToggleRead={handleToggleRead}
                       toggleSelection={toggleSelection}
                        enterSelectionMode={enterSelectionMode}
                        account={rowAccounts?.get(email.account_id)}
                        isTabStop={email.id === tabStopId}
                        onRowNavigate={handleRowNavigate}
                        onRowFocus={setFocusedRowId}
                     />
                   </div>
                 );
              })}
            </div>
             )}
            {searchResults && !naturalLanguage && searchResults.emails.length < searchResults.total_count && (
              <button
                type="button"
                disabled={searchLoading}
                aria-busy={searchLoading}
                onClick={() => void runSearch(searchQuery, searchResults.emails.length)}
                className={cn(
                  "flex w-full items-center justify-center gap-2 p-3 text-sm text-primary hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-primary disabled:opacity-60",
                  isMobile ? "min-h-11" : "pointer-coarse:min-h-11",
                )}
              >
                {searchLoading && <Loader2 size={14} className="animate-spin" aria-hidden="true" />}
                {t("email.list.loadMoreResults")}
              </button>
            )}
            {!searchResults && hasMore && onLoadMore && (
              <div ref={sentinelRef} className="flex w-full items-center justify-center py-3">
                {loading && <Loader2 size={16} className="animate-spin text-muted-foreground" />}
              </div>
            )}
          </>
        )}
      </div>
      <LiveRegion message={t("a11y.showingEmails", { count: displayEmails.length })} />
    </div>
  );
}
