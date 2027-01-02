import type { Mailbox, Wire } from "../data";

/** What narrows a search beside its words. Empty texts narrow nothing. */
export type Filters = { from?: string; to?: string; dateFrom?: string; dateTo?: string; hasAttachment?: boolean; isUnread?: boolean; isStarred?: boolean };
export type Recent = { query: string; filters: Filters };
const KEPT = 8;

export function cleanFilters(filters: Filters): Filters {
  const clean: Filters = {};
  for (const name of ["from", "to", "dateFrom", "dateTo"] as const) if (filters[name]?.trim()) clean[name] = filters[name].trim();
  for (const name of ["hasAttachment", "isUnread", "isStarred"] as const) if (filters[name]) clean[name] = true;
  return clean;
}

const DAY = /^\d{4}-\d{2}-\d{2}$/;
export const isDay = (text: string | undefined) => !text?.trim() || (DAY.test(text.trim()) && !Number.isNaN(Date.parse(text.trim())));

/** A leading question mark asks the assistant instead of looking for words. */
export function wordsOf(query: string): { asks: boolean; words: string } {
  const text = query.trim();
  return text.startsWith("?") ? { asks: true, words: text.slice(1).trim() } : { asks: false, words: text };
}

/** Where a search looks: in one mailbox of one account, or everywhere. */
export type Scope = Pick<Wire.SearchQuery, "account_id" | "folder_id">;
export const scopeOf = (mailbox: Mailbox | undefined): Scope => (mailbox?.kind === "folder" ? { account_id: mailbox.accountId, folder_id: mailbox.folderId } : {});

/** Null when there is not enough to look for. */
export function queryOf(query: string, filters: Filters, scope: Scope): Extract<Mailbox, { kind: "search" }>["query"] | null {
  const { asks, words } = wordsOf(query);
  const clean = cleanFilters(filters);
  if (asks || (words.length < 2 && Object.keys(clean).length === 0)) return null;
  return {
    query: words,
    ...scope,
    from: clean.from,
    to: clean.to,
    has_attachment: clean.hasAttachment,
    is_unread: clean.isUnread,
    is_starred: clean.isStarred,
    date_from: clean.dateFrom,
    date_to: clean.dateTo,
  };
}

/** As the app before this one stored them. Anything unreadable is no history. */
export function parseRecent(stored: string | null): Recent[] {
  try {
    const list: unknown = JSON.parse(stored ?? "[]");
    if (!Array.isArray(list)) return [];
    return list
      .filter((entry): entry is Recent => typeof entry?.query === "string" && typeof entry.filters === "object" && entry.filters !== null)
      .map(({ query, filters }) => ({ query: query.trim(), filters: cleanFilters(filters) }))
      .filter(({ query, filters }) => query !== "" || Object.keys(filters).length > 0)
      .slice(0, KEPT);
  } catch {
    return [];
  }
}

export function remember(recent: readonly Recent[], entry: Recent): Recent[] {
  const same = JSON.stringify(entry);
  return [entry, ...recent.filter((one) => JSON.stringify(one) !== same)].slice(0, KEPT);
}

/** A saved search is one line of text, so its filters become operators. */
export function written({ query, filters }: Recent): string {
  const { from, to, dateFrom, dateTo, hasAttachment, isUnread, isStarred } = cleanFilters(filters);
  return [
    query.trim(),
    from && `from:${formatOperatorValue(from)}`,
    to && `to:${formatOperatorValue(to)}`,
    hasAttachment && "has:attachment",
    isUnread && "is:unread",
    isStarred && "is:starred",
    dateFrom && `after:${dateFrom}`,
    dateTo && `before:${dateTo}`,
  ]
    .filter(Boolean)
    .join(" ");
}

const OPERATORS = [
  { prefix: "from:", description: "Sender email or name" },
  { prefix: "to:", description: "Recipient email or name" },
  { prefix: "has:", description: "Has attachment" },
  { prefix: "is:", description: "Unread, read, or starred" },
  { prefix: "before:", description: "Before date (YYYY-MM-DD)" },
  { prefix: "after:", description: "After date (YYYY-MM-DD)" },
  { prefix: "subject:", description: "Subject contains" },
  { prefix: "in:", description: "In folder" },
] as const;

const HAS_VALUES = ["attachment"] as const;
const IS_VALUES = ["unread", "read", "starred"] as const;
const RECENT_CAP = 5;
const VALUE_CAP = 6;

export interface SearchSuggestion {
  readonly id: string;
  readonly kind: "recent" | "operator" | "value";
  readonly label: string;
  readonly detail?: string;
  readonly insertText: string;
  readonly keepOpen: boolean;
}

/**
 * Extracts the active token before `cursorPos`, handling `in:"Folder Name"`
 * and unquoted `in:Sent Mail` so folder names with spaces do not split mid-token.
 */
export function getSearchWordContext(query: string, cursorPos: number): {
  readonly prefix: string;
  readonly currentWord: string;
  readonly rest: string;
} {
  const clamped = Math.max(0, Math.min(cursorPos, query.length));
  const before = query.slice(0, clamped);
  const rest = query.slice(clamped);

  // Preserve multi-word `in:` folder arguments up to the caret.
  const inMatch = /(^|\s)(in:(?:"[^"]*|[^\s"][^\s]*(?:\s+[^\s:"]+)*))$/.exec(before);
  const token = inMatch?.[2];
  if (token !== undefined) {
    const start = before.length - token.length;
    return {
      prefix: before.slice(0, start),
      currentWord: token,
      rest,
    };
  }

  const lastSpace = before.lastIndexOf(" ");
  if (lastSpace === -1) {
    return { prefix: "", currentWord: before, rest };
  }
  return {
    prefix: before.slice(0, lastSpace + 1),
    currentWord: before.slice(lastSpace + 1),
    rest,
  };
}

function formatOperatorValue(value: string): string {
  return value.includes(" ") ? `"${value}"` : value;
}

export function buildSearchSuggestions(
  query: string,
  cursorPos: number,
  recentSearches: readonly string[],
  contacts: readonly string[],
  folderNames: readonly string[],
): SearchSuggestion[] {
  if (query.length === 0) {
    const items: SearchSuggestion[] = [];
    for (const recent of recentSearches.slice(0, RECENT_CAP)) {
      items.push({
        id: `recent:${recent}`,
        kind: "recent",
        label: recent,
        detail: "Recent search",
        insertText: recent,
        keepOpen: false,
      });
    }
    for (const op of OPERATORS) {
      items.push({
        id: `op:${op.prefix}`,
        kind: "operator",
        label: op.prefix,
        detail: op.description,
        insertText: op.prefix,
        keepOpen: true,
      });
    }
    return items;
  }

  const { prefix, currentWord, rest } = getSearchWordContext(query, cursorPos);
  const lowerWord = currentWord.toLowerCase();
  const colonIdx = lowerWord.indexOf(":");

  if (colonIdx === -1) {
    if (lowerWord.length === 0) return [];
    return OPERATORS.filter((op) => op.prefix.startsWith(lowerWord)).map((op) => ({
      id: `op:${op.prefix}`,
      kind: "operator",
      label: op.prefix,
      detail: op.description,
      insertText: `${prefix}${op.prefix}${rest}`,
      keepOpen: true,
    }));
  }

  const operator = lowerWord.slice(0, colonIdx + 1);
  const rawValue = currentWord.slice(colonIdx + 1).replace(/^"/, "").toLowerCase();

  if (operator === "from:" || operator === "to:") {
    return contacts
      .filter((contact) => contact.toLowerCase().includes(rawValue))
      .slice(0, VALUE_CAP)
      .map((contact) => ({
        id: `val:${operator}${contact}`,
        kind: "value",
        label: `${operator}${contact}`,
        insertText: `${prefix}${operator}${formatOperatorValue(contact)}${rest}`,
        keepOpen: false,
      }));
  }

  if (operator === "has:") {
    return HAS_VALUES.filter((v) => v.startsWith(rawValue)).map((v) => ({
      id: `val:${operator}${v}`,
      kind: "value",
      label: `${operator}${v}`,
      insertText: `${prefix}${operator}${v}${rest}`,
      keepOpen: false,
    }));
  }

  if (operator === "is:") {
    return IS_VALUES.filter((v) => v.startsWith(rawValue)).map((v) => ({
      id: `val:${operator}${v}`,
      kind: "value",
      label: `${operator}${v}`,
      insertText: `${prefix}${operator}${v}${rest}`,
      keepOpen: false,
    }));
  }

  if (operator === "in:") {
    return folderNames
      .filter((folder) => folder.toLowerCase().includes(rawValue))
      .slice(0, VALUE_CAP)
      .map((folder) => ({
        id: `val:${operator}${folder}`,
        kind: "value",
        label: `${operator}${folder}`,
        insertText: `${prefix}${operator}${formatOperatorValue(folder)}${rest}`,
        keepOpen: false,
      }));
  }

  return [];
}
