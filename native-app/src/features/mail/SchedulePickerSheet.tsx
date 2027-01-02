import { useRef, useState } from "react";
import { StyleSheet, Text, TextInput, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import type { SchedulePickerSheetProps } from "./types";

const DEFAULT_CUSTOM_TIME = "09:00";

interface QuickPreset {
  readonly id: string;
  readonly label: string;
  readonly buildDate: (now: Date) => Date;
}

const QUICK_PRESETS: readonly QuickPreset[] = [
  {
    id: "plus-1h",
    label: "In 1 hour",
    buildDate: (now) => new Date(now.getTime() + 1 * 60 * 60 * 1000),
  },
  {
    id: "plus-2h",
    label: "In 2 hours",
    buildDate: (now) => new Date(now.getTime() + 2 * 60 * 60 * 1000),
  },
  {
    id: "plus-4h",
    label: "In 4 hours",
    buildDate: (now) => new Date(now.getTime() + 4 * 60 * 60 * 1000),
  },
  {
    id: "tomorrow-morning",
    label: "Tomorrow morning",
    buildDate: (now) => new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1, 9, 0, 0, 0),
  },
  {
    id: "tomorrow-afternoon",
    label: "Tomorrow afternoon",
    buildDate: (now) => new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1, 14, 0, 0, 0),
  },
  {
    id: "next-monday",
    label: "Next Monday",
    buildDate: (now) => {
      // CHECK: Contract Section 6a uses `(1 - dayOfWeek + 7) % 7 || 7`, which on Monday
      // before 09:00 skips 7 days ahead instead of today 09:00. Preserved per contract.
      const daysUntilMonday = (1 - now.getDay() + 7) % 7 || 7;
      return new Date(now.getFullYear(), now.getMonth(), now.getDate() + daysUntilMonday, 9, 0, 0, 0);
    },
  },
];

function parseCustomDateTime(dateStr: string, timeStr: string): Date | null {
  const dateMatch = /^(\d{4})-(\d{2})-(\d{2})$/.exec(dateStr.trim());
  const timeMatch = /^(\d{2}):(\d{2})$/.exec(timeStr.trim());
  if (!dateMatch || !timeMatch) return null;

  const year = Number(dateMatch[1]);
  const month = Number(dateMatch[2]);
  const day = Number(dateMatch[3]);
  const hours = Number(timeMatch[1]);
  const minutes = Number(timeMatch[2]);

  if (month < 1 || month > 12 || day < 1 || day > 31 || hours > 23 || minutes > 59) {
    return null;
  }

  const dt = new Date(year, month - 1, day, hours, minutes, 0, 0);
  if (
    Number.isNaN(dt.getTime()) ||
    dt.getFullYear() !== year ||
    dt.getMonth() !== month - 1 ||
    dt.getDate() !== day
  ) {
    return null;
  }
  return dt;
}

/**
 * Lets the user pick one of 6 quick schedule presets or a custom date and time.
 *
 * Fixes Section 8 defects: validates against `NaN` / malformed time before calling
 * `toISOString()`, resets both `customDate` and `customTime` on close, and adds a
 * synchronous double-tap guard.
 *
 * CHECK: Contract Section 6a uses HTML `<input type="date">` / `<input type="time">`.
 * No native date/time picker component is shown in shared UI; uses validated
 * `TextInput` fields until a native picker is wired in.
 *
 * CHECK: Contract Section 6a does not define offline behavior; disables submission
 * while offline here unless local-only scheduling is supported.
 */
export function SchedulePickerSheet({
  notice,
  loading = false,
  offline,
  error,
  onSelectTime,
  onRetry,
  onClose,
  onNotify,
  deps,
}: SchedulePickerSheetProps) {
  const nowFn = deps.now ?? Date.now;
  const { fontScale } = useWindowDimensions();
  const largeText = fontScale >= deps.tokens.largeTextScale;

  const [customDate, setCustomDate] = useState("");
  const [customTime, setCustomTime] = useState(DEFAULT_CUSTOM_TIME);
  const [validationError, setValidationError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const submittingRef = useRef(false);

  const handleClose = () => {
    if (submittingRef.current) return;
    setCustomDate("");
    setCustomTime(DEFAULT_CUSTOM_TIME);
    setValidationError(null);
    onClose();
  };

  const submitIso = async (iso: string) => {
    if (submittingRef.current || offline) return;
    submittingRef.current = true;
    setSubmitting(true);
    setValidationError(null);
    try {
      await onSelectTime(iso);
      deps.haptic("success");
    } catch {
      deps.haptic("error");
      onNotify("error", "Could not schedule send.");
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  };

  const handlePreset = (preset: QuickPreset) => {
    const dt = preset.buildDate(new Date(nowFn()));
    void submitIso(dt.toISOString());
  };

  const handleCustomSubmit = () => {
    if (submittingRef.current || offline) return;
    const dt = parseCustomDateTime(customDate, customTime);
    if (!dt) {
      deps.haptic("error");
      setValidationError("Enter a valid date (YYYY-MM-DD) and 24-hour time (HH:MM).");
      return;
    }
    if (dt.getTime() <= nowFn()) {
      deps.haptic("error");
      const msg = "Please choose a time in the future.";
      setValidationError(msg);
      onNotify("error", msg);
      return;
    }
    void submitIso(dt.toISOString());
  };

  const nowDate = new Date(nowFn());

  return (
    <Sheet title="Schedule send" onClose={handleClose}>
      <View style={[styles.body, { gap: deps.tokens.space.m }]}>
        {offline ? (
          <View style={[styles.banner, { paddingHorizontal: deps.tokens.space.l }]}>
            <Status kind="offline" label="Offline — reconnect to schedule a send" />
          </View>
        ) : null}

        {notice ? (
          <Text
            accessibilityRole="text"
            style={[
              styles.notice,
              {
                color: deps.colors.textSecondary,
                paddingHorizontal: deps.tokens.space.l,
              },
            ]}
          >
            {notice}
          </Text>
        ) : null}

        {error ? (
          <ErrorNote
            message={error}
            action={onRetry ? { label: "Try again", onPress: onRetry } : undefined}
          />
        ) : null}

        {loading ? (
          <Loading label="Loading schedule options" />
        ) : (
          <>
            <RowGroup title="Quick options">
              {QUICK_PRESETS.map((preset) => {
                const targetIso = preset.buildDate(nowDate).toISOString();
                return (
                  <Row
                    key={preset.id}
                    testID={`schedule-preset-${preset.id}`}
                    title={preset.label}
                    value={deps.formatScheduleDateTime(targetIso)}
                    disabled={submitting || offline}
                    onPress={() => handlePreset(preset)}
                  />
                );
              })}
            </RowGroup>

            <View style={[styles.customSection, { paddingHorizontal: deps.tokens.space.l, gap: deps.tokens.space.s }]}>
              <Text
                accessibilityRole="header"
                style={[styles.sectionTitle, { color: deps.colors.textSecondary }]}
              >
                Pick date and time
              </Text>
              <View style={[styles.inputsRow, largeText && styles.inputsStacked, { gap: deps.tokens.space.s }]}>
                <View style={styles.inputWrap}>
                  <Text style={[styles.fieldLabel, { color: deps.colors.textSecondary }]}>
                    Date (YYYY-MM-DD)
                  </Text>
                  <TextInput
                    testID="schedule-custom-date"
                    accessibilityLabel="Schedule date, YYYY-MM-DD"
                    value={customDate}
                    onChangeText={(text) => {
                      setCustomDate(text);
                      setValidationError(null);
                    }}
                    placeholder="2027-01-03"
                    placeholderTextColor={deps.colors.textTertiary}
                    editable={!submitting && !offline}
                    autoCapitalize="none"
                    autoCorrect={false}
                    keyboardType="numbers-and-punctuation"
                    style={[
                      styles.input,
                      {
                        color: deps.colors.text,
                        backgroundColor: deps.colors.surface,
                        borderColor: deps.colors.inputBorder,
                        borderRadius: deps.tokens.radius.control,
                      },
                    ]}
                  />
                </View>

                <View style={styles.inputWrap}>
                  <Text style={[styles.fieldLabel, { color: deps.colors.textSecondary }]}>
                    Time (HH:MM)
                  </Text>
                  <TextInput
                    testID="schedule-custom-time"
                    accessibilityLabel="Schedule time, 24-hour HH:MM"
                    value={customTime}
                    onChangeText={(text) => {
                      setCustomTime(text);
                      setValidationError(null);
                    }}
                    placeholder={DEFAULT_CUSTOM_TIME}
                    placeholderTextColor={deps.colors.textTertiary}
                    editable={!submitting && !offline}
                    autoCapitalize="none"
                    autoCorrect={false}
                    keyboardType="numbers-and-punctuation"
                    style={[
                      styles.input,
                      {
                        color: deps.colors.text,
                        backgroundColor: deps.colors.surface,
                        borderColor: deps.colors.inputBorder,
                        borderRadius: deps.tokens.radius.control,
                      },
                    ]}
                  />
                </View>
              </View>

              {validationError ? <ErrorNote message={validationError} /> : null}

              <Button
                testID="schedule-custom-submit"
                kind="primary"
                wide
                label="Schedule send"
                busy={submitting}
                disabled={!customDate.trim() || offline}
                onPress={handleCustomSubmit}
              />
            </View>
          </>
        )}
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { paddingBottom: 16 },
  banner: { flexDirection: "row", alignItems: "center" },
  notice: { fontSize: 14, lineHeight: 20 },
  customSection: { paddingTop: 4 },
  sectionTitle: { fontSize: 13, fontWeight: "600" },
  inputsRow: { flexDirection: "row" },
  inputsStacked: { flexDirection: "column" },
  inputWrap: { flex: 1, gap: 4 },
  fieldLabel: { fontSize: 13 },
  input: {
    minHeight: 44,
    paddingHorizontal: 12,
    paddingVertical: 10,
    borderWidth: StyleSheet.hairlineWidth,
    fontSize: 16,
  },
});
