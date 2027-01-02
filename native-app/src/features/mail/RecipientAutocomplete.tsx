import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  StyleSheet,
  TextInput,
  type TextInputKeyPressEvent,
  useWindowDimensions,
  View,
} from "react-native";

import { ErrorNote } from "../../ui/ErrorNote";
import { Icon } from "../../ui/Icon";
import { Loading } from "../../ui/Loading";
import { Row } from "../../ui/Row";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, radius, space, TOUCH } from "../../ui/tokens";
import { Touch } from "../../ui/Touch";
import {
  type ContactResult,
  EMAIL_RE,
  RECIPIENT_CONTACT_SEARCH_LIMIT,
  RECIPIENT_MIN_QUERY_LENGTH,
  RECIPIENT_SEARCH_DEBOUNCE_MS,
  type RecipientAutocompleteProps,
  type SuggestionItem,
} from "./composeTypes";

export function extractEmailAddress(recipient: string): string {
  const match = recipient.match(/<(.+?)>/);
  return (match?.[1] ?? recipient).trim();
}

export function normalizeRecipientKey(recipient: string): string {
  return extractEmailAddress(recipient).toLowerCase();
}

export function isValidRecipient(recipient: string): boolean {
  return EMAIL_RE.test(extractEmailAddress(recipient));
}

export function formatContactRecipient(contact: ContactResult): string {
  const name = contact.name?.trim();
  if (!name) return contact.email;
  const encodedName = /[,;"\\]/.test(name)
    ? `"${name.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"`
    : name;
  return `${encodedName} <${contact.email}>`;
}

type ChipStatus = "valid" | "duplicate" | "invalid";

type ChipEntry = {
  readonly raw: string;
  readonly key: string;
  readonly status: ChipStatus;
};

/**
 * Recipient chip input with contact and contact-group autocomplete.
 */
export function RecipientAutocomplete({
  accountId,
  label,
  placeholder = "Add recipient",
  value,
  onChange,
  onPendingChange,
  parseRecipients,
  searchApi,
  isOffline = false,
  disabled = false,
  testID,
}: RecipientAutocompleteProps) {
  const { colors } = useTheme();
  const largeText = useWindowDimensions().fontScale >= LARGE_TEXT;

  const [inputValue, setInputValue] = useState("");
  const [suggestions, setSuggestions] = useState<readonly SuggestionItem[]>([]);
  const [showSuggestions, setShowSuggestions] = useState(false);
  const [searching, setSearching] = useState(false);
  const [searchError, setSearchError] = useState<string | null>(null);
  const [activeIndex, setActiveIndex] = useState(-1);

  const mountedRef = useRef(true);
  const requestIdRef = useRef(0);
  const debounceTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const blurTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const selectingSuggestionRef = useRef(false);
  const isComposingRef = useRef(false);
  const inputValueRef = useRef(inputValue);
  inputValueRef.current = inputValue;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (debounceTimerRef.current !== null) {
        clearTimeout(debounceTimerRef.current);
      }
      if (blurTimerRef.current !== null) {
        clearTimeout(blurTimerRef.current);
      }
    };
  }, []);

  useEffect(() => {
    onPendingChange?.(inputValue);
  }, [inputValue, onPendingChange]);

  const chips = useMemo(() => parseRecipients(value), [parseRecipients, value]);

  const chipEntries = useMemo<readonly ChipEntry[]>(() => {
    const seen = new Set<string>();
    const counts = new Map<string, number>();
    return chips.map((raw) => {
      const normalized = normalizeRecipientKey(raw);
      const occurrence = counts.get(normalized) ?? 0;
      counts.set(normalized, occurrence + 1);
      const valid = isValidRecipient(raw);
      const duplicate = seen.has(normalized);
      seen.add(normalized);
      // Invalid takes precedence over duplicate (fixes Section 3 Defect #3).
      const status: ChipStatus = !valid ? "invalid" : duplicate ? "duplicate" : "valid";
      return { raw, key: `${normalized}:${occurrence}`, status };
    });
  }, [chips]);

  const invalidChips = useMemo(
    () => chipEntries.filter((entry) => entry.status === "invalid").map((entry) => entry.raw),
    [chipEntries],
  );

  const runSearch = useCallback(
    async (rawQuery: string) => {
      const query = rawQuery.trim();
      const requestId = ++requestIdRef.current;

      if (query.length < RECIPIENT_MIN_QUERY_LENGTH || !accountId) {
        setSuggestions([]);
        setShowSuggestions(false);
        setSearching(false);
        setSearchError(null);
        setActiveIndex(-1);
        return;
      }

      if (isOffline) {
        setSuggestions([]);
        setShowSuggestions(false);
        setSearching(false);
        setSearchError(null);
        setActiveIndex(-1);
        return;
      }

      setSearching(true);
      setSearchError(null);
      try {
        const [contactResults, groupResults] = await Promise.all([
          searchApi.searchContacts(accountId, query, RECIPIENT_CONTACT_SEARCH_LIMIT),
          searchApi.searchContactGroups(accountId, query),
        ]);
        if (!mountedRef.current || requestId !== requestIdRef.current) return;

        // Groups appear before individual contacts per ordering rules.
        const items: SuggestionItem[] = [
          ...groupResults.map((data): SuggestionItem => ({ kind: "group", data })),
          ...contactResults.map((data): SuggestionItem => ({ kind: "contact", data })),
        ];
        setSuggestions(items);
        setShowSuggestions(items.length > 0);
        setActiveIndex(-1);
      } catch {
        if (!mountedRef.current || requestId !== requestIdRef.current) return;
        // CHECK: Contract silently swallows search errors and clears suggestions;
        // surfacing a recoverable error note here gives offline/failure feedback on mobile.
        setSuggestions([]);
        setShowSuggestions(false);
        setActiveIndex(-1);
        setSearchError("Could not search contacts. Check your connection and try again.");
      } finally {
        if (mountedRef.current && requestId === requestIdRef.current) {
          setSearching(false);
        }
      }
    },
    [accountId, isOffline, searchApi],
  );

  useEffect(() => {
    if (debounceTimerRef.current !== null) {
      clearTimeout(debounceTimerRef.current);
      debounceTimerRef.current = null;
    }
    const trimmed = inputValue.trim();
    if (trimmed.length < RECIPIENT_MIN_QUERY_LENGTH || !accountId || isOffline) {
      requestIdRef.current += 1;
      setSuggestions([]);
      setShowSuggestions(false);
      setSearching(false);
      setSearchError(null);
      setActiveIndex(-1);
      return;
    }
    debounceTimerRef.current = setTimeout(() => {
      void runSearch(inputValue);
    }, RECIPIENT_SEARCH_DEBOUNCE_MS);
  }, [accountId, inputValue, isOffline, runSearch]);

  const appendRecipients = useCallback(
    (incoming: readonly string[]) => {
      const existingNormalized = new Set(chips.map(normalizeRecipientKey));
      const next = [...chips];
      for (const candidate of incoming) {
        const trimmed = candidate.trim();
        if (!trimmed) continue;
        const key = normalizeRecipientKey(trimmed);
        if (!existingNormalized.has(key)) {
          existingNormalized.add(key);
          next.push(trimmed);
        }
      }
      onChange(next.join(", "));
    },
    [chips, onChange],
  );

  const commitRawInput = useCallback(
    (rawText: string) => {
      const trimmed = rawText.trim();
      if (!trimmed) return;
      const parsed = parseRecipients(trimmed);
      appendRecipients(parsed.length > 0 ? parsed : [trimmed]);
      requestIdRef.current += 1;
      inputValueRef.current = "";
      setInputValue("");
      setSuggestions([]);
      setShowSuggestions(false);
      setActiveIndex(-1);
      setSearchError(null);
    },
    [appendRecipients, parseRecipients],
  );

  const commitRawInputRef = useRef(commitRawInput);
  commitRawInputRef.current = commitRawInput;

  const selectSuggestion = useCallback(
    (item: SuggestionItem) => {
      if (blurTimerRef.current !== null) {
        clearTimeout(blurTimerRef.current);
        blurTimerRef.current = null;
      }
      selectingSuggestionRef.current = false;
      inputValueRef.current = "";
      requestIdRef.current += 1;
      if (item.kind === "group") {
        appendRecipients(item.data.member_emails);
      } else {
        appendRecipients([formatContactRecipient(item.data)]);
      }
      setInputValue("");
      setSuggestions([]);
      setShowSuggestions(false);
      setActiveIndex(-1);
      setSearchError(null);
    },
    [appendRecipients],
  );

  const removeChip = useCallback(
    (indexToRemove: number) => {
      if (indexToRemove < 0 || indexToRemove >= chips.length) return;
      const next = chips.filter((_, idx) => idx !== indexToRemove);
      onChange(next.join(", "));
    },
    [chips, onChange],
  );

  const handleChangeText = useCallback(
    (nextText: string) => {
      // CHECK: React Native TextInput lacks DOM compositionstart/compositionend events.
      // Only split on explicit ASCII delimiter suffix `,` or `;` when not composing.
      if (!isComposingRef.current && (nextText.endsWith(",") || nextText.endsWith(";"))) {
        const withoutDelimiter = nextText.slice(0, -1);
        commitRawInput(withoutDelimiter);
        return;
      }
      setInputValue(nextText);
    },
    [commitRawInput],
  );

  const handleKeyPress = useCallback(
    (event: TextInputKeyPressEvent) => {
      if (isComposingRef.current) return;
      const { key } = event.nativeEvent;
      if (key === "Backspace" && inputValue === "" && chips.length > 0) {
        removeChip(chips.length - 1);
      } else if (key === "ArrowDown" && showSuggestions && suggestions.length > 0) {
        setActiveIndex((prev) => (prev + 1) % suggestions.length);
      } else if (key === "ArrowUp" && showSuggestions && suggestions.length > 0) {
        setActiveIndex((prev) => (prev <= 0 ? suggestions.length - 1 : prev - 1));
      } else if (key === "Escape" && showSuggestions) {
        setShowSuggestions(false);
        setActiveIndex(-1);
      } else if (key === "Tab" && inputValue.trim().length > 0) {
        const activeSuggestion = showSuggestions && activeIndex >= 0 ? suggestions[activeIndex] : undefined;
        if (activeSuggestion) {
          selectSuggestion(activeSuggestion);
        } else {
          commitRawInput(inputValue);
        }
      }
    },
    [activeIndex, chips.length, commitRawInput, inputValue, removeChip, selectSuggestion, showSuggestions, suggestions],
  );

  const handleSubmitEditing = useCallback(() => {
    if (isComposingRef.current) return;
    const activeSuggestion = showSuggestions && activeIndex >= 0 ? suggestions[activeIndex] : undefined;
    if (activeSuggestion) {
      selectSuggestion(activeSuggestion);
      return;
    }
    commitRawInput(inputValue);
  }, [activeIndex, commitRawInput, inputValue, selectSuggestion, showSuggestions, suggestions]);

  const handleBlur = useCallback(() => {
    // Delay close slightly so touch taps on suggestions complete without committing partial query (Defect #6).
    if (blurTimerRef.current !== null) {
      clearTimeout(blurTimerRef.current);
    }
    blurTimerRef.current = setTimeout(() => {
      blurTimerRef.current = null;
      if (!mountedRef.current) return;
      const latestInput = inputValueRef.current;
      if (!selectingSuggestionRef.current && latestInput.trim().length > 0) {
        commitRawInputRef.current(latestInput);
      }
      selectingSuggestionRef.current = false;
      setShowSuggestions(false);
      setActiveIndex(-1);
    }, 150);
  }, []);

  const handleFocus = useCallback(() => {
    if (blurTimerRef.current !== null) {
      clearTimeout(blurTimerRef.current);
      blurTimerRef.current = null;
    }
    if (suggestions.length > 0) {
      setShowSuggestions(true);
    }
  }, [suggestions.length]);

  const queryTooShort = inputValue.trim().length < RECIPIENT_MIN_QUERY_LENGTH;

  return (
    <View testID={testID} style={styles.container}>
      <View style={[styles.headerRow, largeText && styles.headerRowStacked]}>
        <Text variant="caption" color="textSecondary" accessibilityRole="header">
          {label}
        </Text>
        {isOffline ? <Status kind="offline" label="Offline" /> : null}
      </View>

      <View
        style={[
          styles.field,
          { backgroundColor: colors.surface, borderColor: invalidChips.length > 0 ? colors.danger : colors.inputBorder },
        ]}
      >
        <View style={[styles.chipList, largeText && styles.chipListStacked]}>
          {chipEntries.map((entry, index) => {
            const chipBackground =
              entry.status === "invalid"
                ? colors.danger
                : entry.status === "duplicate"
                  ? colors.warning
                  : colors.control;
            const chipInk = entry.status === "invalid" ? "onDanger" : "text";
            const statusText =
              entry.status === "invalid"
                ? ", invalid email"
                : entry.status === "duplicate"
                  ? ", duplicate recipient"
                  : "";

            return (
              <View
                key={entry.key}
                testID={`recipient-chip-${index}`}
                style={[styles.chip, largeText && styles.chipFullWidth, { backgroundColor: chipBackground }]}
              >
                <Text
                  variant="secondary"
                  color={chipInk}
                  accessibilityLabel={`${entry.raw}${statusText}`}
                  style={styles.chipText}
                >
                  {entry.raw}
                </Text>
                <Touch
                  testID={`recipient-chip-remove-${index}`}
                  accessibilityLabel={`Remove ${entry.raw}`}
                  accessibilityState={{ disabled }}
                  disabled={disabled}
                  round
                  feedback="dim"
                  onPress={() => removeChip(index)}
                  style={styles.chipRemove}
                >
                  <Icon name="close" size={16} color={chipInk} />
                </Touch>
              </View>
            );
          })}
        </View>

        <TextInput
          testID="recipient-input"
          accessibilityLabel={label}
          accessibilityHint="Type an email address or contact name, then press return or comma to add"
          editable={!disabled}
          value={inputValue}
          onChangeText={handleChangeText}
          onKeyPress={handleKeyPress}
          onSubmitEditing={handleSubmitEditing}
          onBlur={handleBlur}
          onFocus={handleFocus}
          placeholder={chips.length === 0 ? placeholder : ""}
          placeholderTextColor={colors.textTertiary}
          autoCapitalize="none"
          autoCorrect={false}
          keyboardType="email-address"
          returnKeyType="done"
          blurOnSubmit={false}
          style={[styles.input, { color: colors.text }]}
        />
      </View>

      {invalidChips.length > 0 ? (
        <Text
          testID="recipient-invalid-error"
          variant="caption"
          color="danger"
          accessibilityRole="alert"
          style={styles.inlineError}
        >
          Invalid recipients: {invalidChips.join(", ")}
        </Text>
      ) : null}

      {isOffline && !queryTooShort ? (
        <Text variant="caption" color="textSecondary" style={styles.hint}>
          Contact suggestions are unavailable offline. You can still enter full email addresses.
        </Text>
      ) : null}

      {searching ? <Loading inline label="Searching contacts" /> : null}

      {searchError ? (
        <View style={styles.errorWrap}>
          <ErrorNote
            message={searchError}
            action={{ label: "Retry", onPress: () => void runSearch(inputValue) }}
          />
        </View>
      ) : null}

      {showSuggestions && suggestions.length > 0 ? (
        <View
          testID="recipient-suggestions"
          accessibilityRole="list"
          accessibilityLabel="Contact suggestions"
          style={[styles.suggestions, { backgroundColor: colors.raised, borderColor: colors.border }]}
        >
          {suggestions.map((item, idx) => {
            if (item.kind === "group") {
              const count = item.data.member_emails.length;
              return (
                <View
                  key={`group:${item.data.id}`}
                  onTouchStart={() => {
                    selectingSuggestionRef.current = true;
                  }}
                >
                  <Row
                    testID={`recipient-suggestion-${idx}`}
                    title={item.data.name}
                    detail={`${count} ${count === 1 ? "member" : "members"}`}
                    value="Group"
                    selected={activeIndex === idx}
                    onPress={() => selectSuggestion(item)}
                  />
                </View>
              );
            }
            const title = item.data.name ?? item.data.email;
            const detail = item.data.name ? item.data.email : undefined;
            return (
              <View
                key={`contact:${item.data.id}`}
                onTouchStart={() => {
                  selectingSuggestionRef.current = true;
                }}
              >
                <Row
                  testID={`recipient-suggestion-${idx}`}
                  title={title}
                  detail={detail}
                  value={item.data.is_vip ? "VIP" : undefined}
                  selected={activeIndex === idx}
                  onPress={() => selectSuggestion(item)}
                />
              </View>
            );
          })}
        </View>
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create({
  container: { gap: space.xs, paddingHorizontal: space.l },
  headerRow: { flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: space.s },
  headerRowStacked: { flexDirection: "column", alignItems: "flex-start" },
  field: {
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
    paddingHorizontal: space.m,
    paddingVertical: space.s,
    gap: space.s,
  },
  chipList: { flexDirection: "row", flexWrap: "wrap", gap: space.xs },
  chipListStacked: { flexDirection: "column", flexWrap: "nowrap" },
  chip: {
    flexDirection: "row",
    alignItems: "center",
    borderRadius: radius.control,
    paddingLeft: space.m,
    paddingRight: space.xs,
    minHeight: TOUCH,
    maxWidth: "100%",
    gap: space.xs,
  },
  chipFullWidth: { width: "100%", justifyContent: "space-between" },
  chipText: { flexShrink: 1 },
  chipRemove: { minWidth: TOUCH, minHeight: TOUCH, alignItems: "center", justifyContent: "center" },
  input: { minHeight: TOUCH, paddingVertical: space.xs, fontSize: 16 },
  inlineError: { paddingHorizontal: space.xs },
  hint: { paddingHorizontal: space.xs },
  errorWrap: { marginHorizontal: -space.l, paddingTop: space.xs },
  suggestions: {
    borderRadius: radius.card,
    borderWidth: StyleSheet.hairlineWidth,
    overflow: "hidden",
  },
});
