import { useMemo, useState } from "react";
import { Modal, ScrollView, StyleSheet, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { List } from "../../ui/List";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup, SwitchRow } from "../../ui/Row";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { TextField } from "../../ui/TextField";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, radius, space } from "../../ui/tokens";
import type { MailSummary, SearchFilters, SearchScreenProps } from "./types";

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
const ISO_DATE_RE = /^\d{4}-\d{2}-\d{2}$/;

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
  const inMatch = /(^|\s)(in:(?:"[^"]*|[^\s]+(?:\s+[^\s:]+)*))$/.exec(before);
  if (inMatch) {
    const token = inMatch[2];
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
): readonly SearchSuggestion[] {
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
        // Fix contract defect: keep dropdown open so value suggestions appear immediately.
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

  // before:, after:, subject: have no value completions per contract.
  return [];
}

export function countActiveFilters(filters: SearchFilters): number {
  let count = 0;
  if (filters.from?.trim()) count += 1;
  if (filters.to?.trim()) count += 1;
  if (filters.dateFrom?.trim()) count += 1;
  if (filters.dateTo?.trim()) count += 1;
  if (filters.hasAttachment) count += 1;
  if (filters.isUnread) count += 1;
  if (filters.isStarred) count += 1;
  return count;
}

export function validateDateRange(dateFrom?: string, dateTo?: string): string | null {
  const from = dateFrom?.trim();
  const to = dateTo?.trim();
  if (from && !ISO_DATE_RE.test(from)) {
    return "Start date must use YYYY-MM-DD format.";
  }
  if (to && !ISO_DATE_RE.test(to)) {
    return "End date must use YYYY-MM-DD format.";
  }
  if (from && to && from > to) {
    return "Start date must be on or before end date.";
  }
  return null;
}

/**
 * Mail search screen with caret-aware autocomplete and an Advanced Search filter sheet.
 * Fixes contract defects:
 * - Operator selection keeps suggestions open for value completion.
 * - Supports folder names with spaces for `in:`.
 * - Validates `dateFrom <= dateTo` and dismisses filter sheet cleanly.
 */
export function SearchScreen({
  query,
  onQueryChange,
  onSubmitSearch,
  filters,
  onFiltersChange,
  recentSearches,
  contacts,
  folderNames = [],
  results,
  loading,
  loadingSlow = false,
  error,
  offline = false,
  onPressResult,
  onRetry,
  icons,
  testID = "mail-search-screen",
}: SearchScreenProps) {
  const { colors } = useTheme();
  const largeText = useWindowDimensions().fontScale >= LARGE_TEXT;

  const [focused, setFocused] = useState(false);
  const [cursorPos, setCursorPos] = useState(query.length);
  const [filtersOpen, setFiltersOpen] = useState(false);
  const [dateError, setDateError] = useState<string | null>(null);

  const activeFilterCount = useMemo(() => countActiveFilters(filters), [filters]);
  const suggestions = useMemo(
    () => buildSearchSuggestions(query, cursorPos, recentSearches, contacts, folderNames),
    [query, cursorPos, recentSearches, contacts, folderNames],
  );
  const showSuggestions = focused && suggestions.length > 0;

  const handleSelectSuggestion = (suggestion: SearchSuggestion) => {
    onQueryChange(suggestion.insertText);
    setCursorPos(suggestion.insertText.length);
    if (!suggestion.keepOpen) {
      setFocused(false);
    }
  };

  const updateFilter = <K extends keyof SearchFilters>(key: K, value: SearchFilters[K]) => {
    const cleaned = typeof value === "string" ? (value || undefined) : value || undefined;
    const next: SearchFilters = { ...filters, [key]: cleaned };
    setDateError(validateDateRange(next.dateFrom, next.dateTo));
    onFiltersChange(next);
  };

  const handleClearFilters = () => {
    setDateError(null);
    onFiltersChange({});
  };

  const handleApplySearch = () => {
    const rangeError = validateDateRange(filters.dateFrom, filters.dateTo);
    if (rangeError) {
      setDateError(rangeError);
      return;
    }
    setFocused(false);
    setFiltersOpen(false);
    onSubmitSearch(query, filters);
  };

  // CHECK: Contract notes Korean IME Enter bug (`e.isComposing`) from web keydown listeners.
  // React Native TextInput handles IME composition natively before `onSubmitEditing`; we avoid
  // attaching global keyboard listeners or auto-selecting suggestions on Return.

  return (
    <View testID={testID} style={styles.container}>
      <View style={[styles.searchBar, largeText && styles.searchBarStacked]}>
        <View style={styles.searchFieldWrap}>
          <TextField
            testID="search-query-input"
            label="Search mail"
            placeholder="Search or type from:, in:, is:"
            value={query}
            onChangeText={(next) => {
              onQueryChange(next);
              setCursorPos(next.length);
              setFocused(true);
            }}
            onSelectionChange={(event) => setCursorPos(event.nativeEvent.selection.start)}
            onFocus={() => setFocused(true)}
            returnKeyType="search"
            autoCapitalize="none"
            autoCorrect={false}
            onSubmitEditing={handleApplySearch}
          />
        </View>
        <View style={styles.filterButtonWrap}>
          <Button
            testID="advanced-search-trigger"
            kind={activeFilterCount > 0 ? "primary" : "secondary"}
            icon={icons?.filter}
            label={activeFilterCount > 0 ? `Filters (${activeFilterCount})` : "Filters"}
            onPress={() => {
              setFocused(false);
              setFiltersOpen((prev) => !prev);
            }}
          />
        </View>
      </View>

      {offline ? (
        <View testID={`${testID}-offline`} style={styles.banner}>
          <Status kind="offline" label="Offline: searching cached messages only." />
        </View>
      ) : null}

      {showSuggestions ? (
        <View
          testID="search-autocomplete-list"
          accessibilityRole="list"
          accessibilityLabel="Search suggestions"
          style={[styles.dropdown, { backgroundColor: colors.surface, borderColor: colors.border }]}
        >
          <ScrollView keyboardShouldPersistTaps="handled" style={styles.dropdownScroll}>
            {suggestions.map((item) => (
              <Row
                key={item.id}
                testID={`search-suggestion-${item.id}`}
                title={item.label}
                detail={item.detail}
                icon={item.kind === "recent" ? (icons?.clock ?? "refresh") : (icons?.filter ?? "more")}
                onPress={() => handleSelectSuggestion(item)}
              />
            ))}
          </ScrollView>
        </View>
      ) : null}

      {loading && results.length === 0 ? (
        <Loading
          label="Searching messages"
          slow={loadingSlow && onRetry ? { message: "Search is taking longer than expected.", onRetry } : undefined}
        />
      ) : error && results.length === 0 ? (
        <View style={styles.errorWrap}>
          <ErrorNote message={error} action={onRetry ? { label: "Retry", onPress: onRetry } : undefined} />
        </View>
      ) : (
        <List<MailSummary>
          testID="search-results-list"
          data={results}
          keyOf={(item) => item.id}
          estimatedItemSize={largeText ? 140 : 96}
          header={error ? <ErrorNote message={error} action={onRetry ? { label: "Retry", onPress: onRetry } : undefined} /> : undefined}
          empty={
            <EmptyState
              title={query.trim() || activeFilterCount > 0 ? "No matching messages" : "Search your mail"}
              message={
                query.trim() || activeFilterCount > 0
                  ? "Try different keywords or adjust your filters."
                  : "Filter by sender, folder, date, or attachments."
              }
            />
          }
          renderItem={(email) => (
            <Row
              testID={`search-result-${email.id}`}
              overline={email.sender.name?.trim() || email.sender.email}
              title={email.subject}
              detail={email.snippet}
              value={email.receivedAtLabel}
              onPress={() => onPressResult(email)}
              opens
            />
          )}
        />
      )}

      <Modal
        visible={filtersOpen}
        animationType="slide"
        presentationStyle="pageSheet"
        onRequestClose={() => setFiltersOpen(false)}
      >
        <Sheet title="Advanced search" onClose={() => setFiltersOpen(false)}>
          <View testID="advanced-search-panel" style={styles.sheetBody}>
            <View style={styles.fieldGroup}>
              <TextField
                testID="filter-from"
                label="From"
                placeholder="sender@example.com"
                value={filters.from ?? ""}
                onChangeText={(v) => updateFilter("from", v)}
                autoCapitalize="none"
                autoCorrect={false}
              />
              <TextField
                testID="filter-to"
                label="To"
                placeholder="recipient@example.com"
                value={filters.to ?? ""}
                onChangeText={(v) => updateFilter("to", v)}
                autoCapitalize="none"
                autoCorrect={false}
              />
              {/* CHECK: Contract uses HTML `<input type="date">`. Without a new UI library, we accept YYYY-MM-DD text with validation. */}
              <TextField
                testID="filter-date-from"
                label="From date (YYYY-MM-DD)"
                placeholder="2027-01-01"
                value={filters.dateFrom ?? ""}
                onChangeText={(v) => updateFilter("dateFrom", v)}
                autoCapitalize="none"
                autoCorrect={false}
              />
              <TextField
                testID="filter-date-to"
                label="To date (YYYY-MM-DD)"
                placeholder="2027-01-31"
                value={filters.dateTo ?? ""}
                onChangeText={(v) => updateFilter("dateTo", v)}
                autoCapitalize="none"
                autoCorrect={false}
              />
            </View>

            {dateError ? <ErrorNote message={dateError} /> : null}

            <RowGroup title="Options">
              <SwitchRow
                testID="filter-has-attachment"
                title="Has attachment"
                on={Boolean(filters.hasAttachment)}
                onChange={(on) => updateFilter("hasAttachment", on)}
              />
              <SwitchRow
                testID="filter-is-unread"
                title="Unread only"
                on={Boolean(filters.isUnread)}
                onChange={(on) => updateFilter("isUnread", on)}
              />
              <SwitchRow
                testID="filter-is-starred"
                title="Starred only"
                on={Boolean(filters.isStarred)}
                onChange={(on) => updateFilter("isStarred", on)}
              />
            </RowGroup>

            <View style={styles.sheetActions}>
              <Button
                testID="advanced-search-apply"
                kind="primary"
                wide
                label="Search"
                disabled={Boolean(dateError)}
                onPress={handleApplySearch}
              />
              {activeFilterCount > 0 ? (
                <Button
                  testID="advanced-search-clear"
                  kind="plain"
                  wide
                  label="Clear all"
                  onPress={handleClearFilters}
                />
              ) : null}
            </View>
          </View>
        </Sheet>
      </Modal>
    </View>
  );
}

const styles = StyleSheet.create({
  container: { flex: 1 },
  searchBar: {
    flexDirection: "row",
    alignItems: "flex-end",
    gap: space.s,
    paddingHorizontal: space.l,
    paddingTop: space.m,
    paddingBottom: space.s,
  },
  searchBarStacked: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  searchFieldWrap: { flex: 1 },
  filterButtonWrap: { justifyContent: "flex-end" },
  banner: { paddingHorizontal: space.l, paddingBottom: space.s },
  dropdown: {
    marginHorizontal: space.l,
    marginBottom: space.s,
    maxHeight: 256,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
    overflow: "hidden",
  },
  dropdownScroll: { flexGrow: 0 },
  errorWrap: { paddingVertical: space.xl },
  sheetBody: { gap: space.m, paddingBottom: space.l },
  fieldGroup: { paddingHorizontal: space.l, gap: space.m },
  sheetActions: { paddingHorizontal: space.l, gap: space.s },
});
