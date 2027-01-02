import {
  type ComposeClock,
  type ContactGroupSuggestion,
  type ContactSuggestion,
  isNonEmptyString,
  isRecord,
  type RecipientParser,
  type RecipientSearchTransport,
} from "./ports";

export const RECIPIENT_MIN_QUERY_LENGTH = 2;
export const RECIPIENT_SEARCH_DEBOUNCE_MS = 200;
export const RECIPIENT_BLUR_CLOSE_DELAY_MS = 150;
export const RECIPIENT_CONTACT_LIMIT = 5;

const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

export type ChipVisualStatus = "valid" | "duplicate" | "invalid";

export interface RecipientChip {
  /** Stable identifier (fixes Defect #8 unstable index keys & double-tap index shift). */
  readonly id: string;
  readonly raw: string;
  readonly normalizedEmail: string;
  readonly isValid: boolean;
  readonly isDuplicate: boolean;
  /** Precedence: invalid > duplicate > valid (fixes Defect #3). */
  readonly status: ChipVisualStatus;
}

export type RecipientSuggestionItem =
  | { readonly kind: "group"; readonly data: ContactGroupSuggestion }
  | { readonly kind: "contact"; readonly data: ContactSuggestion };

/**
 * Default recipient splitter for `parseRecipientsFn` (implementation NOT SHOWN in contract).
 * Splits on commas or semicolons outside double quotes.
 */
export function defaultParseRecipients(raw: string): readonly string[] {
  const result: string[] = [];
  let current = "";
  let inQuotes = false;
  let escaped = false;

  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i];
    if (ch === undefined) continue;
    if (escaped) {
      current += ch;
      escaped = false;
      continue;
    }
    if (ch === "\\" && inQuotes) {
      current += ch;
      escaped = true;
      continue;
    }
    if (ch === '"') {
      inQuotes = !inQuotes;
      current += ch;
      continue;
    }
    if (!inQuotes && (ch === "," || ch === ";")) {
      const trimmed = current.trim();
      if (trimmed.length > 0) result.push(trimmed);
      current = "";
      continue;
    }
    current += ch;
  }
  const tail = current.trim();
  if (tail.length > 0) result.push(tail);
  return result;
}

export function extractEmailAddress(recipient: string): string {
  const trimmed = recipient.trim();
  const match = /<(.+?)>/.exec(trimmed);
  return (match?.[1] ?? trimmed).trim();
}

export function normalizeRecipientEmail(recipient: string): string {
  return extractEmailAddress(recipient).toLowerCase();
}

export function isValidRecipientEmail(recipient: string): boolean {
  return EMAIL_RE.test(extractEmailAddress(recipient));
}

export function formatContactRecipient(contact: Pick<ContactSuggestion, "name" | "email">): string {
  const email = contact.email.trim();
  const name = contact.name?.trim() ?? "";
  if (name.length === 0) {
    return email;
  }
  const encodedName = /[,;"\\]/.test(name)
    ? `"${name.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"`
    : name;
  return `${encodedName} <${email}>`;
}

/**
 * Evaluates visual chip states with case- and format-insensitive duplicate detection (fixes Defect #2)
 * and invalid-before-duplicate precedence (fixes Defect #3).
 */
export function evaluateRecipientChips(
  entries: readonly { readonly id: string; readonly raw: string }[],
): readonly RecipientChip[] {
  const seen = new Set<string>();
  return entries.map((entry): RecipientChip => {
    const normalizedEmail = normalizeRecipientEmail(entry.raw);
    const isValid = isValidRecipientEmail(entry.raw);
    const isDuplicate = seen.has(normalizedEmail);
    seen.add(normalizedEmail);
    const status: ChipVisualStatus = !isValid ? "invalid" : isDuplicate ? "duplicate" : "valid";
    return {
      id: entry.id,
      raw: entry.raw,
      normalizedEmail,
      isValid,
      isDuplicate,
      status,
    };
  });
}

// ---------------------------------------------------------------------------
// Strict server answer parsing & validation
// ---------------------------------------------------------------------------

export function parseContactSuggestions(raw: unknown): readonly ContactSuggestion[] {
  if (!Array.isArray(raw)) return [];
  const parsed: ContactSuggestion[] = [];
  for (const item of raw) {
    if (!isRecord(item)) continue;
    if (!isNonEmptyString(item.email)) continue;
    const id = typeof item.id === "string" ? item.id : item.email.trim();
    const name = typeof item.name === "string" && item.name.trim().length > 0 ? item.name : null;
    const isVip = item.is_vip === true;
    parsed.push({ id, email: item.email.trim(), name, is_vip: isVip });
  }
  return parsed;
}

export function parseContactGroupSuggestions(raw: unknown): readonly ContactGroupSuggestion[] {
  if (!Array.isArray(raw)) return [];
  const parsed: ContactGroupSuggestion[] = [];
  for (const item of raw) {
    if (!isRecord(item)) continue;
    if (!isNonEmptyString(item.name) || !Array.isArray(item.member_emails)) continue;
    const memberEmails = item.member_emails
      .filter((entry): entry is string => isNonEmptyString(entry))
      .map((entry) => entry.trim());
    const id = typeof item.id === "string" ? item.id : item.name.trim();
    parsed.push({ id, name: item.name.trim(), member_emails: memberEmails });
  }
  return parsed;
}

// ---------------------------------------------------------------------------
// Autocomplete state & controller
// ---------------------------------------------------------------------------

export interface RecipientKeyEvent {
  readonly key: string;
  /** WebKit/Safari IME guard (fixes Defect #4). */
  readonly nativeIsComposing?: boolean;
  readonly keyCode?: number;
}

export interface RecipientAutocompleteState {
  readonly chips: readonly RecipientChip[];
  readonly value: string;
  readonly invalidAddresses: readonly string[];
  readonly inputValue: string;
  readonly suggestions: readonly RecipientSuggestionItem[];
  readonly showSuggestions: boolean;
  readonly activeIndex: number;
  readonly isComposing: boolean;
}

export interface RecipientAutocompleteOptions {
  readonly accountId: string | null;
  readonly initialValue?: string;
  readonly clock: ComposeClock;
  readonly transport: RecipientSearchTransport;
  readonly parseRecipients?: RecipientParser;
  readonly onChange?: (value: string) => void;
  readonly onPendingChange?: (pendingInput: string) => void;
}

export interface RecipientAutocompleteController {
  getState(): RecipientAutocompleteState;
  subscribe(listener: () => void): () => void;
  setAccountId(accountId: string | null): void;
  setExternalValue(value: string): void;
  setInputValue(next: string): void;
  onFocus(): void;
  /** Call when touch/pointer starts pressing a suggestion to prevent blur from committing partial text (fixes Defect #6). */
  beginSuggestionPress(): void;
  onBlur(): void;
  onCompositionStart(): void;
  onCompositionEnd(): void;
  /** Returns true if the key event should be prevented/consumed. */
  onKeyDown(event: RecipientKeyEvent): boolean;
  selectSuggestion(index: number): void;
  removeChipById(chipId: string): void;
  commitInputAsChips(): void;
  dispose(): void;
}

export function createRecipientAutocomplete(
  options: RecipientAutocompleteOptions,
): RecipientAutocompleteController {
  const parseRecipients = options.parseRecipients ?? defaultParseRecipients;
  const listeners = new Set<() => void>();

  let accountId = options.accountId;
  let chipSeq = 0;
  let searchSeq = 0;
  let entries: { readonly id: string; readonly raw: string }[] = [];
  let inputValue = "";
  let suggestions: readonly RecipientSuggestionItem[] = [];
  let showSuggestions = false;
  let activeIndex = -1;
  let isComposing = false;
  let pressingSuggestion = false;
  let cancelDebounce: (() => void) | null = null;
  let cancelBlur: (() => void) | null = null;
  let disposed = false;

  const makeEntry = (raw: string) => ({ id: `chip-${++chipSeq}`, raw });

  function syncEntriesFromValue(value: string): void {
    const parsed = parseRecipients(value);
    const prevByRaw = new Map<string, string[]>();
    for (const entry of entries) {
      const list = prevByRaw.get(entry.raw) ?? [];
      list.push(entry.id);
      prevByRaw.set(entry.raw, list);
    }
    entries = parsed.map((raw) => {
      const reused = prevByRaw.get(raw)?.shift();
      return reused ? { id: reused, raw } : makeEntry(raw);
    });
  }

  if (options.initialValue) {
    syncEntriesFromValue(options.initialValue);
  }

  let state: RecipientAutocompleteState = buildState();

  function buildState(): RecipientAutocompleteState {
    const chips = evaluateRecipientChips(entries);
    const value = entries.map((e) => e.raw).join(", ");
    const invalidAddresses = chips.filter((c) => !c.isValid).map((c) => c.raw);
    return {
      chips,
      value,
      invalidAddresses,
      inputValue,
      suggestions,
      showSuggestions,
      activeIndex,
      isComposing,
    };
  }

  function emit(): void {
    state = buildState();
    for (const listener of [...listeners]) {
      listener();
    }
  }

  function clearDebounce(): void {
    if (cancelDebounce !== null) {
      cancelDebounce();
      cancelDebounce = null;
    }
  }

  function clearBlur(): void {
    if (cancelBlur !== null) {
      cancelBlur();
      cancelBlur = null;
    }
  }

  function appendRecipients(rawList: readonly string[]): void {
    const existingNormalized = new Set(entries.map((e) => normalizeRecipientEmail(e.raw)));
    const added: { readonly id: string; readonly raw: string }[] = [];
    for (const raw of rawList) {
      const trimmed = raw.trim();
      if (trimmed.length === 0) continue;
      const norm = normalizeRecipientEmail(trimmed);
      if (existingNormalized.has(norm)) continue;
      existingNormalized.add(norm);
      added.push(makeEntry(trimmed));
    }
    if (added.length > 0) {
      entries = [...entries, ...added];
      options.onChange?.(entries.map((e) => e.raw).join(", "));
    }
  }

  function clearInputAndDropdown(): void {
    clearDebounce();
    searchSeq += 1;
    inputValue = "";
    suggestions = [];
    showSuggestions = false;
    activeIndex = -1;
    options.onPendingChange?.("");
  }

  async function runSearch(query: string): Promise<void> {
    const trimmed = query.trim();
    const currentAccountId = accountId;
    if (trimmed.length < RECIPIENT_MIN_QUERY_LENGTH || !currentAccountId) {
      searchSeq += 1;
      suggestions = [];
      showSuggestions = false;
      activeIndex = -1;
      emit();
      return;
    }

    const mySeq = ++searchSeq;
    try {
      const [contactRaw, groupRaw] = await Promise.all([
        options.transport.searchContacts(currentAccountId, trimmed, RECIPIENT_CONTACT_LIMIT),
        options.transport.searchContactGroups(currentAccountId, trimmed),
      ]);
      // Fixes Defect #1: ignore stale responses or responses arriving after disposal/selection.
      if (disposed || mySeq !== searchSeq) return;
      const groups = parseContactGroupSuggestions(groupRaw).map(
        (data): RecipientSuggestionItem => ({ kind: "group", data }),
      );
      const contacts = parseContactSuggestions(contactRaw).map(
        (data): RecipientSuggestionItem => ({ kind: "contact", data }),
      );
      // Ordering rule: contact groups before individual contacts.
      suggestions = [...groups, ...contacts];
      showSuggestions = suggestions.length > 0;
      // Fixes Defect #5: always reset activeIndex on new results.
      activeIndex = -1;
      emit();
    } catch {
      if (disposed || mySeq !== searchSeq) return;
      suggestions = [];
      showSuggestions = false;
      activeIndex = -1;
      emit();
    }
  }

  function commitInputAsChips(): void {
    const trimmed = inputValue.trim();
    if (trimmed.length === 0) return;
    const parsed = parseRecipients(trimmed);
    appendRecipients(parsed);
    clearInputAndDropdown();
    emit();
  }

  function selectSuggestion(index: number): void {
    const item = suggestions[index];
    pressingSuggestion = false;
    clearBlur();
    if (!item) return;
    if (item.kind === "group") {
      appendRecipients(item.data.member_emails);
    } else {
      appendRecipients([formatContactRecipient(item.data)]);
    }
    clearInputAndDropdown();
    emit();
  }

  function removeChipById(chipId: string): void {
    const next = entries.filter((e) => e.id !== chipId);
    if (next.length === entries.length) return;
    entries = next;
    options.onChange?.(entries.map((e) => e.raw).join(", "));
    emit();
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    setAccountId(nextAccountId) {
      if (accountId === nextAccountId) return;
      accountId = nextAccountId;
      clearDebounce();
      searchSeq += 1;
      suggestions = [];
      showSuggestions = false;
      activeIndex = -1;
      emit();
    },
    setExternalValue(value) {
      if (value === state.value) return;
      syncEntriesFromValue(value);
      emit();
    },
    setInputValue(next) {
      if (disposed) return;
      inputValue = next;
      options.onPendingChange?.(next);
      clearDebounce();
      if (next.trim().length < RECIPIENT_MIN_QUERY_LENGTH || !accountId) {
        searchSeq += 1;
        suggestions = [];
        showSuggestions = false;
        activeIndex = -1;
        emit();
        return;
      }
      emit();
      cancelDebounce = options.clock.after(RECIPIENT_SEARCH_DEBOUNCE_MS, () => {
        cancelDebounce = null;
        void runSearch(inputValue);
      });
    },
    onFocus() {
      clearBlur();
      if (suggestions.length > 0 && !showSuggestions) {
        showSuggestions = true;
        emit();
      }
    },
    beginSuggestionPress() {
      pressingSuggestion = true;
    },
    onBlur() {
      clearBlur();
      // Fixes Defect #6: do not commit partial search text when tapping a suggestion on touch devices.
      if (!pressingSuggestion && inputValue.trim().length > 0) {
        commitInputAsChips();
      }
      pressingSuggestion = false;
      cancelBlur = options.clock.after(RECIPIENT_BLUR_CLOSE_DELAY_MS, () => {
        cancelBlur = null;
        if (disposed) return;
        if (showSuggestions) {
          showSuggestions = false;
          activeIndex = -1;
          emit();
        }
      });
    },
    onCompositionStart() {
      isComposing = true;
      emit();
    },
    onCompositionEnd() {
      isComposing = false;
      emit();
    },
    onKeyDown(event) {
      // Fixes Defect #4: WebKit/Safari Korean IME Enter guard.
      if (isComposing || event.nativeIsComposing === true || event.keyCode === 229) {
        return false;
      }

      if (event.key === "ArrowDown") {
        if (!showSuggestions || suggestions.length === 0) return false;
        activeIndex = activeIndex < suggestions.length - 1 ? activeIndex + 1 : 0;
        emit();
        return true;
      }

      if (event.key === "ArrowUp") {
        if (!showSuggestions || suggestions.length === 0) return false;
        activeIndex = activeIndex > 0 ? activeIndex - 1 : suggestions.length - 1;
        emit();
        return true;
      }

      if (event.key === "Escape") {
        if (!showSuggestions) return false;
        showSuggestions = false;
        activeIndex = -1;
        emit();
        return true;
      }

      if (event.key === "Enter" || event.key === "Tab" || event.key === "," || event.key === ";") {
        if (showSuggestions && activeIndex >= 0 && activeIndex < suggestions.length) {
          selectSuggestion(activeIndex);
          return true;
        }
        if (inputValue.trim().length > 0) {
          commitInputAsChips();
          return true;
        }
        return false;
      }

      if (event.key === "Backspace" && inputValue === "") {
        const last = entries[entries.length - 1];
        if (!last) return false;
        removeChipById(last.id);
        return true;
      }

      return false;
    },
    selectSuggestion,
    removeChipById,
    commitInputAsChips,
    dispose() {
      disposed = true;
      // Fixes Defect #7: single unified timer cleanup.
      clearDebounce();
      clearBlur();
      searchSeq += 1;
      listeners.clear();
    },
  };
}
