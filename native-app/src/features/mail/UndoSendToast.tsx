import { useCallback, useEffect, useRef, useState } from "react";
import { AppState, StyleSheet, useWindowDimensions, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Button } from "../../ui/Button";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, radius, space } from "../../ui/tokens";
import type { UndoSendToastProps } from "./listTypes";

const TICK_MS = 1000;
const BASE_BOTTOM_PX = 24;
const STACK_STEP_PX = 60;

/**
 * Floating Undo Send toast with deadline-based countdown.
 */
export function UndoSendToast({
  delaySeconds,
  offsetIndex = 0,
  onUndo,
  onComplete,
  offline = false,
  sendingLabel = "Sending…",
  undoLabel = "Undo",
  offlineLabel = "Offline — cannot cancel right now",
  nowMs = () => Date.now(),
  testID = "undo-send-toast",
}: UndoSendToastProps) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const largeText = useWindowDimensions().fontScale >= LARGE_TEXT;

  const clampedSeconds = Math.max(0, Math.round(delaySeconds));
  const [remaining, setRemaining] = useState(clampedSeconds);
  const [cancelled, setCancelled] = useState(false);
  const [undoing, setUndoing] = useState(false);
  const [undoError, setUndoError] = useState<string | null>(null);

  const deadlineRef = useRef(nowMs() + clampedSeconds * 1000);
  const cancelledRef = useRef(false);
  const completedRef = useRef(false);
  const undoingRef = useRef(false);
  const onCompleteRef = useRef(onComplete);
  onCompleteRef.current = onComplete;
  const nowMsRef = useRef(nowMs);
  nowMsRef.current = nowMs;

  const syncRemaining = useCallback(() => {
    if (cancelledRef.current) return;
    const msLeft = deadlineRef.current - nowMsRef.current();
    const nextSeconds = Math.max(0, Math.ceil(msLeft / 1000));
    setRemaining(nextSeconds);
    if (nextSeconds === 0 && !completedRef.current) {
      completedRef.current = true;
      onCompleteRef.current();
    }
  }, []);

  useEffect(() => {
    const nextClamped = Math.max(0, Math.round(delaySeconds));
    deadlineRef.current = nowMsRef.current() + nextClamped * 1000;
    completedRef.current = false;
    cancelledRef.current = false;
    undoingRef.current = false;
    setCancelled(false);
    setUndoing(false);
    setUndoError(null);
    syncRemaining();

    const interval = setInterval(syncRemaining, TICK_MS);
    const appStateSub = AppState.addEventListener("change", (state) => {
      if (state === "active") {
        syncRemaining();
      }
    });

    return () => {
      clearInterval(interval);
      appStateSub.remove();
    };
  }, [delaySeconds, syncRemaining]);

  const handleUndo = useCallback(async () => {
    if (cancelledRef.current || completedRef.current || undoingRef.current) return;
    undoingRef.current = true;
    setUndoing(true);
    setUndoError(null);
    try {
      const result: unknown = await onUndo();
      if (result === "tooLate") {
        setUndoError("Too late to cancel.");
        return;
      }
      cancelledRef.current = true;
      setCancelled(true);
    } catch {
      setUndoError("Couldn't cancel send.");
    } finally {
      undoingRef.current = false;
      setUndoing(false);
    }
  }, [onUndo]);

  if (cancelled || (remaining <= 0 && !undoError)) {
    return null;
  }

  const progressFraction = Math.max(0, Math.min(1, remaining / Math.max(1, clampedSeconds)));
  const bottomOffset = Math.max(BASE_BOTTOM_PX, insets.bottom + space.m) + offsetIndex * STACK_STEP_PX;

  return (
    <View
      testID={testID}
      accessibilityLiveRegion="polite"
      style={[
        styles.toast,
        {
          bottom: bottomOffset,
          backgroundColor: colors.raised,
          borderColor: colors.border,
        },
      ]}
    >
      <View style={[styles.row, largeText && styles.rowStacked]}>
        <View style={styles.left}>
          <View
            testID={`${testID}-countdown`}
            accessibilityLabel={`${remaining} seconds remaining`}
            style={[styles.countdownBadge, { borderColor: colors.primary }]}
          >
            <Text variant="caption" color="text" style={styles.tabular}>
              {remaining}
            </Text>
          </View>
          <View style={styles.textWrap}>
            <Text variant="secondary" color="text">
              {sendingLabel}
            </Text>
            {offline ? <Status kind="offline" label={offlineLabel} /> : null}
            {undoError ? <Status kind="failed" label={undoError} /> : null}
          </View>
        </View>
        <Button
          testID={`${testID}-undo`}
          kind="plain"
          label={undoLabel}
          busy={undoing}
          disabled={offline || undoing}
          onPress={() => void handleUndo()}
        />
      </View>
      <View style={[styles.progressTrack, { backgroundColor: colors.control }]}>
        <View
          style={[
            styles.progressFill,
            { backgroundColor: colors.primary, width: `${Math.round(progressFraction * 100)}%` },
          ]}
        />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  toast: {
    position: "absolute",
    left: space.l,
    right: space.l,
    borderRadius: radius.card,
    borderWidth: StyleSheet.hairlineWidth,
    paddingHorizontal: space.m,
    paddingTop: space.s,
    paddingBottom: space.s,
    gap: space.s,
    elevation: 4,
  },
  row: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: space.m,
  },
  rowStacked: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  left: {
    flex: 1,
    flexDirection: "row",
    alignItems: "center",
    gap: space.m,
  },
  countdownBadge: {
    width: 30,
    height: 30,
    borderRadius: 15,
    borderWidth: 2,
    alignItems: "center",
    justifyContent: "center",
  },
  tabular: {
    fontVariant: ["tabular-nums"],
  },
  textWrap: {
    flex: 1,
    gap: 2,
  },
  progressTrack: {
    height: 3,
    borderRadius: 2,
    overflow: "hidden",
  },
  progressFill: {
    height: "100%",
  },
});
