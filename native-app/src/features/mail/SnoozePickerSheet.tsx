import { useCallback, useMemo, useRef, useState } from "react";
import { Modal, StyleSheet, View } from "react-native";

import { Button } from "../../ui/Button";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { TextField } from "../../ui/TextField";
import { space } from "../../ui/tokens";
import type { SnoozePickerSheetProps, SnoozeQuickOptionKey } from "./types";

const DEFAULT_CUSTOM_TIME = "09:00";
const DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
const TIME_RE = /^(\d{2}):(\d{2})$/;

interface QuickOptionDef {
  readonly key: SnoozeQuickOptionKey;
  readonly label: string;
}

const QUICK_OPTIONS: readonly QuickOptionDef[] = [
  { key: "laterToday", label: "Later today" },
  { key: "tomorrowMorning", label: "Tomorrow morning" },
  { key: "tomorrowEvening", label: "Tomorrow evening" },
  { key: "thisWeekend", label: "This weekend" },
  { key: "nextWeek", label: "Next week" },
  { key: "nextMonth", label: "Next month" },
] as const;

/**
 * Computes the snooze target Date in local time per the contract's 6 fixed quick picks.
 */
export function computeSnoozeDate(option: SnoozeQuickOptionKey, baseNow: Date): Date {
  const dt = new Date(baseNow.getTime());
  switch (option) {
    case "laterToday":
      // CHECK: Contract notes `now + 3 hours` lands tomorrow when invoked after 21:00.
      // Preserving the +3h offset here while displaying the formatted day/time in the row value so it is transparent.
      dt.setHours(dt.getHours() + 3);
      return dt;
    case "tomorrowMorning":
      dt.setDate(dt.getDate() + 1);
      dt.setHours(9, 0, 0, 0);
      return dt;
    case "tomorrowEvening":
      dt.setDate(dt.getDate() + 1);
      dt.setHours(18, 0, 0, 0);
      return dt;
    case "thisWeekend": {
      const daysUntilSaturday = (6 - dt.getDay() + 7) % 7 || 7;
      dt.setDate(dt.getDate() + daysUntilSaturday);
      dt.setHours(9, 0, 0, 0);
      return dt;
    }
    case "nextWeek":
      dt.setDate(dt.getDate() + 7);
      dt.setHours(9, 0, 0, 0);
      return dt;
    case "nextMonth":
      dt.setDate(dt.getDate() + 30);
      dt.setHours(9, 0, 0, 0);
      return dt;
  }
}

export function parseCustomSnoozeDate(dateStr: string, timeStr: string): Date | null {
  const dMatch = DATE_RE.exec(dateStr.trim());
  const tMatch = TIME_RE.exec(timeStr.trim());
  if (!dMatch || !tMatch) return null;

  const year = Number(dMatch[1]);
  const month = Number(dMatch[2]);
  const day = Number(dMatch[3]);
  const hour = Number(tMatch[1]);
  const minute = Number(tMatch[2]);

  if (month < 1 || month > 12 || day < 1 || day > 31 || hour > 23 || minute > 59) {
    return null;
  }

  const dt = new Date(year, month - 1, day, hour, minute, 0, 0);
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

function formatPreview(dt: Date): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${dt.getMonth() + 1}/${dt.getDate()} ${pad(dt.getHours())}:${pad(dt.getMinutes())}`;
}

/**
 * Snooze picker sheet with 6 quick-pick options and validated custom date/time.
 * Fixes contract defects:
 * - Guards against empty/invalid `customTime` (no `RangeError` on `toISOString()`).
 * - Guards against double-taps and closes automatically after `onSnooze` succeeds.
 * - Resets both `customDate` and `customTime` on close.
 */
export function SnoozePickerSheet({
  visible,
  onClose,
  onSnooze,
  onValidationError,
  loading = false,
  error,
  offline = false,
  now = () => new Date(),
  testID = "snooze-picker-sheet",
}: SnoozePickerSheetProps) {
  const [customDate, setCustomDate] = useState("");
  const [customTime, setCustomTime] = useState(DEFAULT_CUSTOM_TIME);
  const [localError, setLocalError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const submittingRef = useRef(false);

  const handleClose = useCallback(() => {
    setCustomDate("");
    setCustomTime(DEFAULT_CUSTOM_TIME);
    setLocalError(null);
    onClose();
  }, [onClose]);

  const submitIso = useCallback(
    async (isoString: string) => {
      if (submittingRef.current || offline) return;
      submittingRef.current = true;
      setSubmitting(true);
      setLocalError(null);
      try {
        await onSnooze(isoString);
        handleClose();
      } catch {
        setLocalError("Could not snooze this message. Please try again.");
      } finally {
        submittingRef.current = false;
        setSubmitting(false);
      }
    },
    [handleClose, offline, onSnooze],
  );

  const handleQuickPick = (key: SnoozeQuickOptionKey) => {
    const target = computeSnoozeDate(key, now());
    void submitIso(target.toISOString());
  };

  const handleCustomSubmit = () => {
    const dt = parseCustomSnoozeDate(customDate, customTime);
    if (!dt) {
      const msg = "Enter a valid date (YYYY-MM-DD) and time (HH:MM).";
      setLocalError(msg);
      onValidationError?.(msg);
      return;
    }
    if (dt.getTime() <= now().getTime()) {
      const msg = "Pick a future date and time.";
      setLocalError(msg);
      onValidationError?.(msg);
      return;
    }
    void submitIso(dt.toISOString());
  };

  const quickPreviews = useMemo(() => {
    const current = now();
    return QUICK_OPTIONS.map((opt) => ({
      ...opt,
      preview: formatPreview(computeSnoozeDate(opt.key, current)),
    }));
  }, [now, visible]);

  const displayError = localError ?? error ?? null;
  const disableControls = submitting || loading || offline;

  return (
    <Modal visible={visible} animationType="slide" presentationStyle="pageSheet" onRequestClose={handleClose}>
      <Sheet title="Snooze until" onClose={handleClose}>
        <View testID={testID} style={styles.body}>
          {offline ? (
            <View testID={`${testID}-offline`} style={styles.banner}>
              <Status kind="offline" label="Snooze requires an internet connection." />
            </View>
          ) : null}

          {loading ? (
            <Loading label="Loading snooze options" inline />
          ) : (
            <>
              <RowGroup title="Quick picks">
                {quickPreviews.map((opt) => (
                  <Row
                    key={opt.key}
                    testID={`snooze-quick-${opt.key}`}
                    title={opt.label}
                    value={opt.preview}
                    disabled={disableControls}
                    onPress={() => handleQuickPick(opt.key)}
                  />
                ))}
              </RowGroup>

              <View style={styles.customSection}>
                {/* CHECK: Contract uses HTML `<input type="date">` and `<input type="time">`. Using TextField until a native date/time picker is supplied. */}
                <TextField
                  testID="snooze-custom-date"
                  label="Custom date (YYYY-MM-DD)"
                  placeholder="2027-01-15"
                  value={customDate}
                  onChangeText={(val) => {
                    setCustomDate(val);
                    setLocalError(null);
                  }}
                  disabled={disableControls}
                  autoCapitalize="none"
                  autoCorrect={false}
                />
                <TextField
                  testID="snooze-custom-time"
                  label="Custom time (HH:MM)"
                  placeholder="09:00"
                  value={customTime}
                  onChangeText={(val) => {
                    setCustomTime(val);
                    setLocalError(null);
                  }}
                  disabled={disableControls}
                  autoCapitalize="none"
                  autoCorrect={false}
                />
                {displayError ? <ErrorNote message={displayError} /> : null}
                <Button
                  testID="snooze-custom-submit"
                  kind="primary"
                  wide
                  label="Snooze"
                  busy={submitting}
                  disabled={disableControls || !customDate.trim() || !customTime.trim()}
                  onPress={handleCustomSubmit}
                />
              </View>
            </>
          )}
        </View>
      </Sheet>
    </Modal>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.m, paddingBottom: space.l },
  banner: { paddingHorizontal: space.l },
  customSection: { paddingHorizontal: space.l, gap: space.m },
});
